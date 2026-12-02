"""Review loops: author -> independent reviewers -> rework -> re-audit, until a verdict.

A lead asks for one by adding ``review`` to ``delegate_project_work``: the
author is that delegation's Worker; each reviewer role becomes its own
ordinary Worker delegated afresh for every round, whose brief carries only
what to audit (the lead's subject, the delivery checkpoint SHA and the
earlier rounds' findings), never the author's transcript or reasoning. A
reviewer's final answer ends with ``REVIEW_VERDICT: pass|fail|impasse``.
Every ``fail`` round continues the author's own session (``follow_up``) with
the failing reviewers' findings; the next round audits the new result with
new reviewers. The loop ends only on a round where every reviewer passes
(``passed``) or on a reported impasse: a reviewer's ``impasse`` verdict or a
missing verdict, the author's ``AUTHOR_VERDICT: impasse`` reply, or an author
that did not complete. There is no round limit.

The loop is advanced by the lead's ``poll`` of its ``review-loop-...`` handle
(``wait``), from the dispatch evidence each time: no executor, timer or queue
of its own. Its record (``NAMESPACE``, one per loop, record CAS) keeps only
the spec and the Workers each round started, so a replayed poll never starts
a reviewer twice. Delegation, follow_up and the reviewer accept reuse the
Coordinator's own audited owners (``coordinator_workers.delegate``,
``session_control.control_session``, ``review_project_work``).

Entry points: ``create``, ``wait``, ``is_loop_id``, ``advance`` (pure over ports).
"""
from __future__ import annotations

import hashlib
import time
import uuid
from copy import deepcopy

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger
from lib.storage.errors import StorageError

logger = get_logger(__name__)

NAMESPACE = 'project.review_loop.v1'
LOOP_PREFIX = 'review-loop-'

ROLE_CHECKLISTS = {
    role: _rb.call('review_loops', {'action': 'role_checklist', 'role': role})
    for role in ('correctness', 'overclaim', 'references')
}
TERMINAL = frozenset({'completed', 'failed', 'interrupted', 'truncated', 'superseded', 'cancelled'})


def is_loop_id(identity) -> bool:
    return bool(_rb.call('review_loops', {'action': 'is_loop_id', 'identity': identity}))


def loop_id_for(delegation_key: str) -> str:
    return _rb.call('review_loops', {'action': 'loop_id_for', 'delegation_key': delegation_key})


def reviewer_verdict(content) -> str | None:
    """The last ``REVIEW_VERDICT:`` line of a reviewer's final answer, lowercased."""
    return _rb.call('review_loops', {'action': 'reviewer_verdict', 'content': content or ''})


def validate_spec(review) -> dict:
    """The normalized ``review`` argument of a delegation; raises ValueError with the fix."""
    return _rb.call('review_loops', {'action': 'validate_spec', 'review': review})


def _label(reviewer, index):
    return _rb.invoke('review_loops', 'reviewer_label', reviewer=reviewer, index=int(index))


# ── pure advance over ports ────────────────────────────────────────────────

def _content(view):
    return (((view or {}).get('execution') or {}).get('result') or {}).get('content') or ''


def _reviewer_brief(loop, round_number, reviewer, author):
    return _rb.invoke('review_loops', 'reviewer_brief',
        loop_obj=loop, round_number=int(round_number), reviewer=reviewer, author=author,
    )


def _rework_instruction(round_number, failures):
    return _rb.invoke('review_loops', 'rework_instruction',
        round_number=int(round_number), failures=[[label, content] for label, content in failures],
    )


def advance(loop: dict, ports) -> tuple[bool, list[str]]:
    """Take every step the evidence allows; returns ``(changed, pending assignment ids)``.

    ``ports`` provides ``view(assignment_id, settlement_only=False)``, ``delegate(title, brief, key)`` -> id,
    ``follow_up(view, instruction, key)`` -> assignment id, ``accept(view, note)``.
    """
    changed, pending, _ = _advance(loop, ports)
    return changed, pending


def _advance(loop: dict, ports) -> tuple[bool, list[str], list[str]]:
    """``advance`` plus the pending Workers whose assignment storage is absent.

    A missing assignment is not a failed one: another process may have created
    it and lost the acknowledgement, or the birth may never have committed. It
    stays pending and is reported apart, so a wait never treats it as a
    settlement and a later poll can still find the durable Worker.
    """
    changed = False
    views = {}

    class _Cached:
        def view(self, identity, *, settlement_only=False):
            key = (identity, bool(settlement_only))
            if key not in views:
                views[key] = ports.view(identity, settlement_only=settlement_only)
            return views[key]

        def __getattr__(self, name):
            return getattr(ports, name)

    cached = _Cached()
    while loop['outcome'] is None:
        step, pending = _step(loop, cached)
        changed = changed or step
        if not step or pending:
            # Workers just started are never read before their birth.
            missing = [identity for identity in _active_workers(loop)
                       if views.get((identity, True), {}).get('missing')]
            return changed, pending, missing
    return changed, [], []


def _end(loop, status, reason):
    loop['outcome'] = {'status': status, 'reason': reason, 'round': len(loop['rounds'])}
    return True, []


def _active_workers(loop):
    """The current phase's Workers, with a rework's predecessor attempt excluded."""
    return _rb.call('review_loops', {'action': 'active_workers', 'loop_obj': loop})


def _status(view):
    return _rb.call('review_loops', {'action': 'worker_status', 'view': view})


def _pending(workers, views):
    return _rb.invoke('review_loops', 'pending_workers', workers=workers, views=views)


def _step(loop, ports):
    workers = _active_workers(loop)
    views = {identity: ports.view(identity, settlement_only=True) for identity in workers}
    rounds = loop['rounds']
    author_id = (loop['authorAssignmentId'] if not rounds else
                 (rounds[-1]['rework'] or {}).get('assignmentId') if rounds[-1].get('rework') else None)
    if author_id is not None and views.get(author_id, {}).get('missing'):
        return _end(loop, 'impasse',
                    'the author assignment is unavailable after a restart; its result cannot be audited')
    if pending := _pending(workers, views):
        return False, pending
    rounds = loop['rounds']
    if not rounds or rounds[-1].get('rework'):
        author_id = next(iter(workers))
        view = views[author_id]
        if rounds and _status(view) == 'completed':
            view = ports.view(author_id)
            if pending := _pending(workers, {author_id: view}):
                return False, pending
            has_impasse = _rb.invoke('review_loops', 'has_author_impasse', content=_content(view))
            if has_impasse and _status(view) == 'completed':
                return _end(loop, 'impasse', 'the author reported an impasse on the findings (AUTHOR_VERDICT)')
        status = _status(view)
        if status != 'completed':
            return _end(loop, 'impasse', f'the author ended {status}; its result cannot be audited')
        execution = view['execution']
        number = len(rounds) + 1
        author = {'assignmentId': author_id, 'attemptId': execution.get('attemptId'),
                  'resultRevision': execution.get('resultRevision'),
                  'checkpointSha': ((view.get('delivery') or {}).get('checkpointSha') or None)}
        reviewers = []
        for index, reviewer in enumerate(loop['reviewers']):
            label = _label(reviewer, index)
            identity = ports.delegate(
                f'Review r{number} {label}: {loop["title"]}'[:160],
                _reviewer_brief(loop, number, reviewer, author), f'{loop["loopId"]}:r{number}:{label}')
            reviewers.append({'label': label, 'assignmentId': identity, 'verdict': None})
        current = {'round': number, 'author': author, 'reviewers': reviewers, 'findings': None,
                   'rework': None}
        if not author['checkpointSha']:
            current['subjectDiagnostic'] = 'exact_author_result_lookup_unsupported'
        rounds.append(current)
        return True, [reviewer['assignmentId'] for reviewer in reviewers]
    current = rounds[-1]
    views = {identity: ports.view(identity) if _status(view) == 'completed' else view
             for identity, view in views.items()}
    if pending := _pending(workers, views):
        return False, pending
    failures = []
    uncertified = {}
    statuses = {}
    for reviewer in current['reviewers']:
        view = views[reviewer['assignmentId']]
        status = _status(view)
        statuses[reviewer['label']] = status
        verdict = reviewer_verdict(_content(view)) if status == 'completed' else None
        if verdict == 'pass':
            facts = [
                (identifier, int(revision))
                for identifier, revision in _rb.invoke('review_loops', 'extract_review_facts', content=_content(view))
            ]
            if not facts or not ports.evidence_current(view, facts):
                uncertified[reviewer['label']] = ('REVIEW_VERDICT pass lacks a REVIEW_FACT binding' if not facts
                    else 'REVIEW_VERDICT pass lacks verified current source evidence')
                verdict = None
        reviewer['verdict'] = verdict or 'missing'
        if status == 'completed' and not view.get('review'):
            ports.accept(view, f'Review loop {loop["loopId"]} round {current["round"]}: verdict '
                               f'{reviewer["verdict"]} recorded; no files to publish.')
        if verdict == 'fail':
            failures.append((reviewer['label'], _content(view)))
    verdict_outcome = _rb.invoke('review_loops', 'evaluate_review_round_verdicts',
        reviewers=current['reviewers'], statuses={k: v or '' for k, v in statuses.items()},
        uncertified=uncertified, round_number=int(current['round']),
    )
    if verdict_outcome['decision'] in ('passed', 'impasse'):
        return _end(loop, verdict_outcome['decision'], verdict_outcome['reason'])
    current['findings'] = '\n\n'.join(f'{label}: {content.strip()}' for label, content in failures)
    author_view = ports.view(current['author']['assignmentId'], settlement_only=True)
    identity = ports.follow_up(author_view, _rework_instruction(current['round'], failures),
                               f'{loop["loopId"]}:rework{current["round"]}')
    current['rework'] = {'assignmentId': identity, 'fromAttemptId': current['author']['attemptId']}
    return True, [identity]


def summary(loop: dict, pending=(), missing=()) -> dict:
    """The poll view of one loop."""
    return _rb.invoke('review_loops', 'loop_summary', loop_obj=loop, pending=list(pending), missing=list(missing))


# ── durable record ────────────────────────────────────────────────────────

def _client(write=False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _key(owner, project, loop_id):
    return f'{owner}:{hashlib.sha256(project.encode("utf-8")).hexdigest()}:{loop_id}'


def scope_for_task(task, scope):
    """Bind loop evidence to the live Coordinator tenant, not a caller-supplied loop ID."""
    from lib.identity import PrincipalContext
    principal = PrincipalContext.from_payload(task.get('_principalContext') or {})
    if principal.owner_user_id != scope['user_id']:
        raise PermissionError('Review loop owner does not match this Coordinator')
    return {**scope, 'tenant_id': principal.tenant_id}


def create(scope: dict, *, loop_id: str, author_assignment_id: str, title: str, brief: str, review: dict,
           client=None) -> dict:
    """Record a new loop for a delegation; a replay returns the existing record unchanged."""
    client = client or _client
    spec = validate_spec(review)
    key = _key(scope['user_id'], scope['project_path'], loop_id)
    existing = client().query('record.get', {'namespace': NAMESPACE, 'key': key})
    if existing is not None:
        return existing['value']
    value = {'version': 1, 'loopId': loop_id, 'owner': scope['user_id'], 'projectPath': scope['project_path'],
             'coordinatorId': scope['conversation_id'], 'authorAssignmentId': author_assignment_id,
             'bindingRevision': scope.get('binding_revision'), 'tenantId': scope.get('tenant_id'),
             'title': title, 'subject': spec['subject'] or brief, 'reviewers': spec['reviewers'],
             'rounds': [], 'outcome': None, 'createdAt': int(time.time() * 1000)}
    try:
        client(write=True).command('record.put', {'namespace': NAMESPACE, 'key': key, 'value': value,
                                                  'expected_version': 0}, 'review-loop:' + uuid.uuid4().hex)
    except StorageError as error:
        if error.code != 'database_conflict':
            raise
        return client().query('record.get', {'namespace': NAMESPACE, 'key': key})['value']
    return value


def read(scope: dict, loop_id: str, *, client=None) -> tuple[dict, int]:
    client = client or _client
    row = client().query('record.get', {'namespace': NAMESPACE,
                                        'key': _key(scope['user_id'], scope['project_path'], loop_id)})
    value = row.get('value') if isinstance(row, dict) else None
    if (not isinstance(value, dict) or value.get('owner') != scope['user_id']
            or value.get('projectPath') != scope['project_path']
            or value.get('coordinatorId') != scope['conversation_id']):
        raise ValueError(f'{loop_id} is not a review loop of this lead; delegate_project_work with review '
                         'returns review_loop_id')
    if (value.get('bindingRevision') is not None and scope.get('binding_revision') is not None
            and value['bindingRevision'] != scope['binding_revision']):
        raise ValueError(f'{loop_id} belongs to another Coordinator binding; start a new authorized turn')
    if (value.get('tenantId') is not None and scope.get('tenant_id') is not None
            and value['tenantId'] != scope['tenant_id']):
        raise PermissionError(f'{loop_id} belongs to another tenant')
    return value, int(row['version'])


def save(scope: dict, loop: dict, version: int, *, client=None) -> int:
    client = client or _client
    client(write=True).command('record.put', {
        'namespace': NAMESPACE, 'key': _key(scope['user_id'], scope['project_path'], loop['loopId']),
        'value': loop, 'expected_version': version}, 'review-loop:' + uuid.uuid4().hex)
    return version + 1


# The storage record.list protocol page bound; a pending-loop scan pages through it.
_RECORD_LIST_LIMIT = 1000


def pending_for_scope(scope: dict, *, client=None) -> list[dict]:
    """Every unfinished review loop of this owner/project/Coordinator, read-only.

    The loop record namespace is keyed by owner and project hash, so a restart
    or a compaction that lost the handle is recovered without a new index:
    this is the same durable record a poll advances, listed by its own prefix.
    A loop whose binding no longer matches is returned as stale evidence (a
    poll still refuses it); a record of another tenant is not listed.
    """
    client = client or _client
    owner, project = scope['user_id'], scope['project_path']
    prefix = f'{owner}:{hashlib.sha256(project.encode("utf-8")).hexdigest()}:'
    rows, after = [], ''
    while True:
        payload = {'namespace': NAMESPACE, 'prefix': prefix, 'limit': _RECORD_LIST_LIMIT}
        if after:
            payload['after_key'] = after
        page = client().query('record.list', payload) or []
        rows.extend(page)
        if len(page) < _RECORD_LIST_LIMIT:
            break
        after = page[-1]['key']
    loops = []
    for row in rows:
        value = row.get('value') if isinstance(row, dict) else None
        if (not isinstance(value, dict) or value.get('owner') != owner
                or value.get('projectPath') != project
                or value.get('coordinatorId') != scope.get('conversation_id')
                or value.get('outcome') is not None):
            continue
        if (value.get('tenantId') is not None and scope.get('tenant_id') is not None
                and value['tenantId'] != scope['tenant_id']):
            continue
        loop_id = value.get('loopId')
        if not is_loop_id(loop_id) or not str(row.get('key', '')).endswith(':' + loop_id):
            continue
        try:
            loops.append(_pending_summary(value, scope))
        except (KeyError, TypeError):
            logger.warning('[ReviewLoop] pending record %s has an unsupported shape', loop_id,
                           exc_info=True)
    loops.sort(key=lambda item: (item['created_at'], item['loop_id']))
    return loops


def _pending_summary(loop: dict, scope: dict) -> dict:
    """One compact pending-loop row for a continuation or a Worker listing."""
    return _rb.invoke('review_loops', 'pending_loop_summary', loop_obj=loop, scope=scope)


class _Ports:
    """The Coordinator's own owners, audited exactly as the lead's direct calls."""

    def __init__(self, task, scope):
        from lib.project_dispatch.repository import ProjectDispatchRepository
        from lib.project_dispatch.service import ProjectDispatchService
        self.task, self.scope = task, scope
        self.repository = ProjectDispatchRepository(scope['user_id'], scope['project_path'])
        self.service = ProjectDispatchService(self.repository)

    def view(self, assignment_id, *, settlement_only=False):
        """The Worker's coordinator view; a birth still in progress reads as pending, a refused one as failed."""
        from lib.project_dispatch.admission import reread_on_contention
        from lib.project_dispatch.repository import ProjectDispatchError
        from . import coordinator_births
        starting = coordinator_births.unfinished(self.task, [assignment_id])
        failures = coordinator_births.failures(self.task, [assignment_id])
        try:
            return reread_on_contention(self.task, lambda: self.service.view_for_coordinator(
                assignment_id, scope=self.scope, settlement_only=settlement_only),
                label='review loop view', effect_free=True)
        except ProjectDispatchError as error:
            if 'not found' not in str(error):
                raise
            # Absence does not prove that a birth in another task did not
            # commit, or that a failed birth's acknowledgement preceded its
            # effect. Only an explicit refusal that started no execution is
            # proven failed; everything else stays pending (visible, never
            # silently treated as an audited failure).
            refused = bool(failures) and all(
                (birth.failure or {}).get('execution_started') is False for birth in failures.values())
            execution = {'status': 'failed'} if refused and not starting else None
            view = {'assignmentId': assignment_id, 'execution': execution, 'review': None}
            if execution is None and not starting:
                view['missing'] = True
            return view

    def delegate(self, title, brief, key):
        from . import coordinator_births
        from .coordinator_workers import delegate
        loop_id = key.split(':', 1)[0]
        try:
            return delegate(self.task, self.scope,
                            {'title': title, 'brief': brief, 'idempotency_key': key, 'board_task_keys': []},
                            repository=self.repository, _worker_role='reviewer',
                            review_loop_id=loop_id if is_loop_id(loop_id) else None)['assignment_id']
        except coordinator_births.BirthFailed as failure:
            raise ValueError(f'review loop reviewer could not start: {failure.payload}') from failure

    def follow_up(self, view, instruction, key):
        from lib.turn_lifecycle import get_turn
        from .session_control import control_session
        execution = view['execution']
        conversation = view['request']['recipientId']
        turn = get_turn(conversation, execution['turnId'], user_id=self.scope['user_id'], include_projection=False)
        result = control_session(self.task, self.scope, {
            'conversation_id': conversation, 'turn_id': execution['turnId'],
            'attempt_id': execution['attemptId'], 'action': 'follow_up',
            'expected_revision': turn['projectionRevision'], 'instruction': instruction,
            'idempotency_key': key})
        return result.get('assignment_id') or view['assignmentId']

    def evidence_current(self, view, bindings):
        from lib.identity import PrincipalContext
        from lib.memory.working_facts.service import query_dependency_facts
        from lib.memory.working_facts.dependencies import assess_dependency
        from lib.memory.working_facts.repository import FactsUnavailable
        principal = PrincipalContext.system(subject_id='review-loop', scopes=(),
                                            owner_user_id=self.scope['user_id'],
                                            tenant_id=self.scope.get('tenant_id'))
        conversation_id = view['request']['recipientId']
        try:
            facts = query_dependency_facts(conversation_id, principal=principal,
                                           ids=[identifier for identifier, _revision in bindings])['facts']
        except FactsUnavailable:
            return False
        by_id = {fact['id']: fact for fact in facts}
        return all((fact := by_id.get(identifier)) is not None
                   and fact['kind'] == 'observation' and fact['status'] == 'observed'
                   and assess_dependency(fact, revision, revision)[0] == 'current'
                   and any(source['kind'] in ('artifact', 'file', 'tool_result')
                           for source in fact['sources'])
                   for identifier, revision in bindings)

    def accept(self, view, note):
        from lib.project_dispatch.admission import reread_on_contention
        from .coordinator_tools import _audited_worker_control
        arguments = {'assignment_id': view['assignmentId'], 'decision': 'accept', 'note': note,
                     'result_revision': view['execution']['resultRevision']}
        _audited_worker_control(self.task, self.scope, 'review_project_work', arguments,
                                lambda: reread_on_contention(self.task, lambda: self.service.review_for_coordinator(
                                    self.task, self.scope, arguments), label='review loop accept'))


def _advance_saved(task, scope, loop_id, ports, *, client=None):
    loop, version = read(scope, loop_id, client=client)
    working = deepcopy(loop)
    changed, pending, missing = _advance(working, ports)
    if changed:
        save(scope, working, version, client=client)
    return working, pending, missing


def _refresh(scope, loop_id, ports, *, client):
    """Refresh pending execution evidence, never issue a command or parse a result."""
    loop, _ = read(scope, loop_id, client=client)
    workers = _active_workers(loop)
    views = {identity: ports.view(identity, settlement_only=True) for identity in workers}
    return (loop, _pending(workers, views),
            [identity for identity, view in views.items() if view.get('missing')])


def _loop_attempts(states):
    """Exclude all members of these loops from the waiter's unnamed news."""
    return _rb.invoke('review_loops', 'loop_attempts', loops=[loop for loop, _, _ in states])


def wait(task, scope, loop_ids, *, wait_s, mode='any', runtime_context=None, ports=None, client=None,
         wait_workers=None):
    """A lead's ``poll`` of review loops: advance each, then wait on their pending Workers.

    Returns when a loop reached its verdict (mode=all: every one), when a Worker
    outside these loops settled (its news is returned too, never swallowed),
    on new input, Stop, or when ``wait_s`` passes.
    """
    if len(set(loop_ids)) != len(loop_ids):
        raise ValueError('Review loop IDs must be distinct')
    ports = ports or _Ports(task, scope)
    if wait_workers is None:
        from .coordinator_workers import wait_for_workers as wait_workers
    deadline = time.monotonic() + wait_s
    while True:
        states = [_advance_saved(task, scope, loop_id, ports, client=client) for loop_id in loop_ids]
        loops = [summary(loop, pending, missing) for loop, pending, missing in states]
        ended = [loop for loop in loops if loop['status'] in ('passed', 'impasse')]
        if (ended if mode == 'any' else len(ended) == len(loops)):
            return {'review_loops': loops, 'wait': 'settled'}
        remaining = deadline - time.monotonic()
        pending = list(dict.fromkeys(
            identity for loop in loops for identity in loop['pending']
            if identity not in set(loop.get('unavailable') or ())))
        if remaining <= 0 or not pending:
            return {'review_loops': loops, 'wait': 'timeout' if wait_s else 'snapshot'}
        attempts = _loop_attempts(states)
        result = wait_workers(task, scope, pending, wait_s=remaining, mode='any', runtime_context=runtime_context,
                              loop_attempts=attempts)
        foreign = [row for row in result.get('workers') or () if row.get('assignment_id') not in attempts]
        reason = result.get('wait')
        if reason in (None, 'settled', 'progress') and time.monotonic() >= deadline:
            reason = 'timeout'
        if reason not in (None, 'settled', 'progress') or foreign:
            # Once the wait is interrupted, do not start or review work even
            # if the metadata refresh finds a result ready for the next poll.
            states = [_refresh(scope, loop_id, ports, client=client) for loop_id in loop_ids]
            outcome = {'review_loops': [summary(loop, pending, missing)
                                        for loop, pending, missing in states],
                       'wait': reason or 'settled'}
            if foreign:
                outcome['workers'] = foreign
            for name in ('waiting', 'instruction'):
                if name in result and (foreign or name == 'waiting'):
                    outcome[name] = result[name]
            return outcome
