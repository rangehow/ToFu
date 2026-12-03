"""Review loops: author -> independent reviewers -> rework -> re-audit, until a verdict."""
from __future__ import annotations

import time
import uuid
from copy import deepcopy

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger
from lib.storage.errors import StorageError

logger = get_logger(__name__)
NAMESPACE = 'project.review_loop.v1'
LOOP_PREFIX = 'review-loop-'
ROLE_CHECKLISTS = {r: _rb.call('review_loops', {'action': 'role_checklist', 'role': r})
                   for r in ('correctness', 'overclaim', 'references')}
TERMINAL = frozenset({'completed', 'failed', 'interrupted', 'truncated', 'superseded', 'cancelled'})
_RECORD_LIST_LIMIT = 1000


def is_loop_id(identity) -> bool:
    return bool(_rb.call('review_loops', {'action': 'is_loop_id', 'identity': identity}))


def loop_id_for(delegation_key: str) -> str:
    return _rb.call('review_loops', {'action': 'loop_id_for', 'delegation_key': delegation_key})


def reviewer_verdict(content) -> str | None:
    return _rb.call('review_loops', {'action': 'reviewer_verdict', 'content': content or ''})


def validate_spec(review) -> dict:
    return _rb.call('review_loops', {'action': 'validate_spec', 'review': review})


def _label(reviewer, index):
    return _rb.invoke('review_loops', 'reviewer_label', reviewer=reviewer, index=int(index))


def _content(view):
    return (((view or {}).get('execution') or {}).get('result') or {}).get('content') or ''


def _reviewer_brief(loop, round_number, reviewer, author):
    return _rb.invoke('review_loops', 'reviewer_brief',
        loop_obj=loop, round_number=int(round_number), reviewer=reviewer, author=author)


def _rework_instruction(round_number, failures):
    return _rb.invoke('review_loops', 'rework_instruction',
        round_number=int(round_number), failures=[[l, c] for l, c in failures])


def advance(loop: dict, ports) -> tuple[bool, list[str]]:
    changed, pending, _ = _advance(loop, ports)
    return changed, pending


def _advance(loop: dict, ports) -> tuple[bool, list[str], list[str]]:
    changed, views = False, {}
    class _Cached:
        def view(self, ident, *, settlement_only=False):
            key = (ident, bool(settlement_only))
            if key not in views:
                views[key] = ports.view(ident, settlement_only=settlement_only)
            return views[key]
        def __getattr__(self, name):
            return getattr(ports, name)
    cached = _Cached()
    while loop['outcome'] is None:
        step, pending = _step(loop, cached)
        changed = changed or step
        if not step or pending:
            missing = [i for i in _active_workers(loop) if views.get((i, True), {}).get('missing')]
            return changed, pending, missing
    return changed, [], []


def _end(loop, status, reason):
    loop['outcome'] = {'status': status, 'reason': reason, 'round': len(loop['rounds'])}
    return True, []


def _active_workers(loop):
    return _rb.call('review_loops', {'action': 'active_workers', 'loop_obj': loop})


def _status(view):
    return _rb.call('review_loops', {'action': 'worker_status', 'view': view})


def _pending(workers, views):
    return _rb.invoke('review_loops', 'pending_workers', workers=workers, views=views)


def _step(loop, ports):
    workers = _active_workers(loop)
    views = {i: ports.view(i, settlement_only=True) for i in workers}
    rounds = loop['rounds']
    author_id = (loop['authorAssignmentId'] if not rounds
                 else (rounds[-1]['rework'] or {}).get('assignmentId') if rounds[-1].get('rework') else None)
    if author_id is not None and views.get(author_id, {}).get('missing'):
        return _end(loop, 'impasse', 'the author assignment is unavailable after a restart; its result cannot be audited')
    if pending := _pending(workers, views):
        return False, pending
    if not rounds or rounds[-1].get('rework'):
        author_id = next(iter(workers))
        view = views[author_id]
        if rounds and _status(view) == 'completed':
            view = ports.view(author_id)
            if pending := _pending(workers, {author_id: view}):
                return False, pending
            if _rb.invoke('review_loops', 'has_author_impasse', content=_content(view)) and _status(view) == 'completed':
                return _end(loop, 'impasse', 'the author reported an impasse on the findings (AUTHOR_VERDICT)')
        if (st := _status(view)) != 'completed':
            return _end(loop, 'impasse', f'the author ended {st}; its result cannot be audited')
        ex, number = view['execution'], len(rounds) + 1
        author = {'assignmentId': author_id, 'attemptId': ex.get('attemptId'),
                  'resultRevision': ex.get('resultRevision'),
                  'checkpointSha': ((view.get('delivery') or {}).get('checkpointSha') or None)}
        reviewers = []
        for idx, rev in enumerate(loop['reviewers']):
            lbl = _label(rev, idx)
            aid = ports.delegate(f'Review r{number} {lbl}: {loop["title"]}'[:160],
                                 _reviewer_brief(loop, number, rev, author), f'{loop["loopId"]}:r{number}:{lbl}')
            reviewers.append({'label': lbl, 'assignmentId': aid, 'verdict': None})
        cur = {'round': number, 'author': author, 'reviewers': reviewers, 'findings': None, 'rework': None,
               **({'subjectDiagnostic': 'exact_author_result_lookup_unsupported'} if not author['checkpointSha'] else {})}
        rounds.append(cur)
        return True, [r['assignmentId'] for r in reviewers]
    cur = rounds[-1]
    views = {i: ports.view(i) if _status(v) == 'completed' else v for i, v in views.items()}
    if pending := _pending(workers, views):
        return False, pending
    failures, uncertified, statuses = [], {}, {}
    for rev in cur['reviewers']:
        view = views[rev['assignmentId']]
        st = _status(view)
        statuses[rev['label']] = st
        verdict = reviewer_verdict(_content(view)) if st == 'completed' else None
        if verdict == 'pass':
            facts = [(fid, int(frev)) for fid, frev in _rb.invoke('review_loops', 'extract_review_facts', content=_content(view))]
            if not facts or not ports.evidence_current(view, facts):
                uncertified[rev['label']] = ('REVIEW_VERDICT pass lacks a REVIEW_FACT binding' if not facts
                                             else 'REVIEW_VERDICT pass lacks verified current source evidence')
                verdict = None
        rev['verdict'] = verdict or 'missing'
        if st == 'completed' and not view.get('review'):
            ports.accept(view, f'Review loop {loop["loopId"]} round {cur["round"]}: verdict {rev["verdict"]} recorded; no files to publish.')
        if verdict == 'fail':
            failures.append((rev['label'], _content(view)))
    vo = _rb.invoke('review_loops', 'evaluate_review_round_verdicts',
        reviewers=cur['reviewers'], statuses={k: v or '' for k, v in statuses.items()},
        uncertified=uncertified, round_number=int(cur['round']))
    if vo['decision'] in ('passed', 'impasse'):
        return _end(loop, vo['decision'], vo['reason'])
    cur['findings'] = '\n\n'.join(f'{l}: {c.strip()}' for l, c in failures)
    av = ports.view(cur['author']['assignmentId'], settlement_only=True)
    aid = ports.follow_up(av, _rework_instruction(cur['round'], failures), f'{loop["loopId"]}:rework{cur["round"]}')
    cur['rework'] = {'assignmentId': aid, 'fromAttemptId': cur['author']['attemptId']}
    return True, [aid]


def summary(loop: dict, pending=(), missing=()) -> dict:
    return _rb.invoke('review_loops', 'loop_summary', loop_obj=loop, pending=list(pending), missing=list(missing))


def _client(write=False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _key(owner, project, loop_id):
    return _rb.invoke('domain_batch2_ops', 'review_loop_prefix', owner=int(owner), project=str(project)) + str(loop_id)


def scope_for_task(task, scope):
    from lib.identity import PrincipalContext
    principal = PrincipalContext.from_payload(task.get('_principalContext') or {})
    if principal.owner_user_id != scope['user_id']:
        raise PermissionError('Review loop owner does not match this Coordinator')
    return {**scope, 'tenant_id': principal.tenant_id}


def create(scope: dict, *, loop_id: str, author_assignment_id: str, title: str, brief: str, review: dict, client=None) -> dict:
    client, spec = client or _client, validate_spec(review)
    key = _key(scope['user_id'], scope['project_path'], loop_id)
    if (existing := client().query('record.get', {'namespace': NAMESPACE, 'key': key})) is not None:
        return existing['value']
    val = {'version': 1, 'loopId': loop_id, 'owner': scope['user_id'], 'projectPath': scope['project_path'],
           'coordinatorId': scope['conversation_id'], 'authorAssignmentId': author_assignment_id,
           'bindingRevision': scope.get('binding_revision'), 'tenantId': scope.get('tenant_id'),
           'title': title, 'subject': spec['subject'] or brief, 'reviewers': spec['reviewers'],
           'rounds': [], 'outcome': None, 'createdAt': int(time.time() * 1000)}
    try:
        client(write=True).command('record.put', {'namespace': NAMESPACE, 'key': key, 'value': val,
                                                  'expected_version': 0}, 'review-loop:' + uuid.uuid4().hex)
    except StorageError as error:
        if error.code != 'database_conflict':
            raise
        return client().query('record.get', {'namespace': NAMESPACE, 'key': key})['value']
    return val


def read(scope: dict, loop_id: str, *, client=None) -> tuple[dict, int]:
    client = client or _client
    row = client().query('record.get', {'namespace': NAMESPACE, 'key': _key(scope['user_id'], scope['project_path'], loop_id)})
    res = _rb.invoke('domain_batch2_ops', 'validate_review_loop_record', row=row, scope=scope, loop_id=loop_id)
    return res['value'], int(res['version'])


def save(scope: dict, loop: dict, version: int, *, client=None) -> int:
    (client or _client)(write=True).command('record.put', {
        'namespace': NAMESPACE, 'key': _key(scope['user_id'], scope['project_path'], loop['loopId']),
        'value': loop, 'expected_version': version}, 'review-loop:' + uuid.uuid4().hex)
    return version + 1


def pending_for_scope(scope: dict, *, client=None) -> list[dict]:
    client = client or _client
    prefix = _rb.invoke('domain_batch2_ops', 'review_loop_prefix', owner=int(scope['user_id']), project=str(scope['project_path']))
    rows, after = [], ''
    while True:
        payload = {'namespace': NAMESPACE, 'prefix': prefix, 'limit': _RECORD_LIST_LIMIT,
                   **({'after_key': after} if after else {})}
        page = client().query('record.list', payload) or []
        rows.extend(page)
        if len(page) < _RECORD_LIST_LIMIT:
            break
        after = page[-1]['key']
    return _rb.invoke('domain_batch2_ops', 'filter_pending_review_loops', rows=rows, scope=scope)


def _pending_summary(loop: dict, scope: dict) -> dict:
    return _rb.invoke('review_loops', 'pending_loop_summary', loop_obj=loop, scope=scope)


class _Ports:
    def __init__(self, task, scope):
        from lib.project_dispatch.repository import ProjectDispatchRepository
        from lib.project_dispatch.service import ProjectDispatchService
        self.task, self.scope = task, scope
        self.repository = ProjectDispatchRepository(scope['user_id'], scope['project_path'])
        self.service = ProjectDispatchService(self.repository)

    def view(self, assignment_id, *, settlement_only=False):
        from lib.project_dispatch.admission import reread_on_contention
        from lib.project_dispatch.repository import ProjectDispatchError
        from . import coordinator_births
        starting, failures = coordinator_births.unfinished(self.task, [assignment_id]), coordinator_births.failures(self.task, [assignment_id])
        try:
            return reread_on_contention(self.task, lambda: self.service.view_for_coordinator(
                assignment_id, scope=self.scope, settlement_only=settlement_only), label='review loop view', effect_free=True)
        except ProjectDispatchError as error:
            if 'not found' not in str(error):
                raise
            refused = bool(failures) and all((b.failure or {}).get('execution_started') is False for b in failures.values())
            ex = {'status': 'failed'} if refused and not starting else None
            return {'assignmentId': assignment_id, 'execution': ex, 'review': None,
                    **({'missing': True} if ex is None and not starting else {})}

    def delegate(self, title, brief, key):
        from . import coordinator_births
        from .coordinator_workers import delegate
        lid = key.split(':', 1)[0]
        try:
            return delegate(self.task, self.scope, {'title': title, 'brief': brief, 'idempotency_key': key, 'board_task_keys': []},
                            repository=self.repository, _worker_role='reviewer',
                            review_loop_id=lid if is_loop_id(lid) else None)['assignment_id']
        except coordinator_births.BirthFailed as failure:
            raise ValueError(f'review loop reviewer could not start: {failure.payload}') from failure

    def follow_up(self, view, instruction, key):
        from lib.turn_lifecycle import get_turn
        from .session_control import control_session
        ex, conv = view['execution'], view['request']['recipientId']
        turn = get_turn(conv, ex['turnId'], user_id=self.scope['user_id'], include_projection=False)
        res = control_session(self.task, self.scope, {'conversation_id': conv, 'turn_id': ex['turnId'],
            'attempt_id': ex['attemptId'], 'action': 'follow_up', 'expected_revision': turn['projectionRevision'],
            'instruction': instruction, 'idempotency_key': key})
        return res.get('assignment_id') or view['assignmentId']

    def evidence_current(self, view, bindings):
        from lib.identity import PrincipalContext
        from lib.memory.working_facts.dependencies import assess_dependency
        from lib.memory.working_facts.repository import FactsUnavailable
        from lib.memory.working_facts.service import query_dependency_facts
        principal = PrincipalContext.system(subject_id='review-loop', scopes=(),
            owner_user_id=self.scope['user_id'], tenant_id=self.scope.get('tenant_id'))
        try:
            facts = query_dependency_facts(view['request']['recipientId'], principal=principal,
                                           ids=[fid for fid, _ in bindings])['facts']
        except FactsUnavailable:
            return False
        by_id = {f['id']: f for f in facts}
        return all((f := by_id.get(fid)) is not None and f['kind'] == 'observation' and f['status'] == 'observed'
                   and assess_dependency(f, rev, rev)[0] == 'current'
                   and any(s['kind'] in ('artifact', 'file', 'tool_result') for s in f['sources'])
                   for fid, rev in bindings)

    def accept(self, view, note):
        from lib.project_dispatch.admission import reread_on_contention
        from .coordinator_tools import _audited_worker_control
        args = {'assignment_id': view['assignmentId'], 'decision': 'accept', 'note': note,
                'result_revision': view['execution']['resultRevision']}
        _audited_worker_control(self.task, self.scope, 'review_project_work', args,
            lambda: reread_on_contention(self.task, lambda: self.service.review_for_coordinator(self.task, self.scope, args),
                                         label='review loop accept'))


def _advance_saved(task, scope, loop_id, ports, *, client=None):
    loop, version = read(scope, loop_id, client=client)
    working = deepcopy(loop)
    changed, pending, missing = _advance(working, ports)
    if changed:
        save(scope, working, version, client=client)
    return working, pending, missing


def _refresh(scope, loop_id, ports, *, client):
    loop, _ = read(scope, loop_id, client=client)
    workers = _active_workers(loop)
    views = {i: ports.view(i, settlement_only=True) for i in workers}
    return loop, _pending(workers, views), [i for i, v in views.items() if v.get('missing')]


def _loop_attempts(states):
    return _rb.invoke('review_loops', 'loop_attempts', loops=[l for l, _, _ in states])


def wait(task, scope, loop_ids, *, wait_s, mode='any', runtime_context=None, ports=None, client=None, wait_workers=None):
    if len(set(loop_ids)) != len(loop_ids):
        raise ValueError('Review loop IDs must be distinct')
    ports = ports or _Ports(task, scope)
    if wait_workers is None:
        from .coordinator_workers import wait_for_workers as wait_workers
    deadline = time.monotonic() + wait_s
    while True:
        states = [_advance_saved(task, scope, lid, ports, client=client) for lid in loop_ids]
        loops = [summary(l, p, m) for l, p, m in states]
        ended = [l for l in loops if l['status'] in ('passed', 'impasse')]
        if ended if mode == 'any' else len(ended) == len(loops):
            return {'review_loops': loops, 'wait': 'settled'}
        remaining = deadline - time.monotonic()
        pending = list(dict.fromkeys(i for l in loops for i in l['pending'] if i not in set(l.get('unavailable') or ())))
        if remaining <= 0 or not pending:
            return {'review_loops': loops, 'wait': 'timeout' if wait_s else 'snapshot'}
        attempts = _loop_attempts(states)
        result = wait_workers(task, scope, pending, wait_s=remaining, mode='any', runtime_context=runtime_context, loop_attempts=attempts)
        foreign = [r for r in result.get('workers') or () if r.get('assignment_id') not in attempts]
        reason = result.get('wait')
        if reason in (None, 'settled', 'progress') and time.monotonic() >= deadline:
            reason = 'timeout'
        if reason not in (None, 'settled', 'progress') or foreign:
            states = [_refresh(scope, lid, ports, client=client) for lid in loop_ids]
            outcome = {'review_loops': [summary(l, p, m) for l, p, m in states], 'wait': reason or 'settled',
                       **({'workers': foreign} if foreign else {})}
            for k in ('waiting', 'instruction'):
                if k in result and (foreign or k == 'waiting'):
                    outcome[k] = result[k]
            return outcome
