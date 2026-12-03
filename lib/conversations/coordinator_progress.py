"""Coordinator task board facade backed by Rust progress & evidence ops."""
from __future__ import annotations

import hashlib
import json
import threading
import time
import uuid
from copy import deepcopy
from functools import lru_cache

try:
    import orjson as _orjson
except ImportError:
    _orjson = None

from lib.conversations import _rust_bridge as _rb
from lib.conversations.coordinator_reports import CONTRACT
from lib.conversations.project_coordination import ProjectCoordinationRepository
from lib.conversations.project_identity import normalize_project_path, project_channel_key
from lib.identity import require_user_id
from lib.log import get_logger
from lib.storage.errors import StorageError
from lib.tools.contracts import check_argument_alternatives

logger = get_logger(__name__)
POLICY = CONTRACT['taskProgress']
_PLAN_STATUSES = frozenset({'pending', 'in_progress', 'completed'})
_REASON_STATUSES = frozenset({'pending', 'cancelled'})
_BLOCKER_STATUSES = frozenset({'pending', 'in_progress'})
_OPEN_TASK_STATUSES = _BLOCKER_STATUSES
_DEAD_DEPENDENCY_PHASES = frozenset({'awaiting_review', 'awaiting_delivery', 'delivered', 'held', 'ended'})


def _common_payload(kind):
    required = None
    for branch in CONTRACT['$defs']['progressBlocker']['oneOf']:
        if branch['properties']['kind']['const'] == kind:
            names = [n for n in branch['required'] if n != 'kind']
            required = names if required is None else [n for n in required if n in names]
    return tuple(required or ())


BLOCKER_PAYLOADS = {
    b['properties']['kind']['const']: _common_payload(b['properties']['kind']['const'])
    for b in CONTRACT['$defs']['progressBlocker']['oneOf']
}
_BLOCKER_PAYLOAD_DICT = {k: list(v) for k, v in BLOCKER_PAYLOADS.items()}
_PENDING_HELP = _rb.call('progress', {'action': 'pending_help'})
_VALID_PROGRESS_DIGESTS_LOCK = threading.Lock()
_VALID_PROGRESS_DIGESTS: dict[tuple[str, bytes], None] = {}
_VALID_PROGRESS_DIGESTS_LIMIT = 512


@lru_cache(maxsize=8)
def _validator(definition):
    from jsonschema import Draft202012Validator
    return Draft202012Validator({'$schema': CONTRACT['$schema'], '$defs': CONTRACT['$defs'],
                                 '$ref': '#/$defs/' + definition})


def _progress_canonical_digest(value) -> bytes | None:
    if _orjson is None:
        return None
    try:
        return hashlib.blake2b(_orjson.dumps(value, option=_orjson.OPT_SORT_KEYS), digest_size=16).digest()
    except (TypeError, ValueError):
        return None


def _is_plain_json_value(value) -> bool:
    stack = [value]
    while stack:
        cur = stack.pop()
        t = type(cur)
        if t in (str, int, float, bool) or cur is None:
            continue
        if t is list:
            stack.extend(cur)
        elif t is dict and all(type(k) is str for k in cur):
            stack.extend(cur.values())
        else:
            return False
    return True


def validate_progress(value, definition, *, decoded: bool = False):
    digest = _progress_canonical_digest(value) if (decoded or _is_plain_json_value(value)) else None
    if digest is not None and (definition, digest) in _VALID_PROGRESS_DIGESTS:
        return value
    error = next(_validator(definition).iter_errors(value), None)
    if error is not None:
        where = '/'.join(str(part) for part in error.absolute_path)
        raise ValueError('Invalid task board' + (' at ' + where if where else '') + ': ' + error.message)
    if digest is None:
        json.dumps(value, ensure_ascii=False).encode('utf-8')
    else:
        with _VALID_PROGRESS_DIGESTS_LOCK:
            if len(_VALID_PROGRESS_DIGESTS) >= _VALID_PROGRESS_DIGESTS_LIMIT:
                _VALID_PROGRESS_DIGESTS.pop(next(iter(_VALID_PROGRESS_DIGESTS)))
            _VALID_PROGRESS_DIGESTS[(definition, digest)] = None
    return value


def blocker_problem(blocker):
    return _rb.invoke('progress', 'blocker_problem', blocker=blocker, blocker_payloads=_BLOCKER_PAYLOAD_DICT)


def check_blockers(tasks, previous, assignment_problem, *, require_pending=True):
    checks = _rb.invoke('mailbox_progress_ops', 'plan_check_blockers',
        tasks=list(tasks), previous=list(previous), blocker_payloads=_BLOCKER_PAYLOAD_DICT,
        pending_help=_PENDING_HELP, require_pending=bool(require_pending))
    for item in checks:
        if item['kind'] == 'active_dispatch':
            why = assignment_problem(item['assignment_id'])
            if why:
                raise ValueError(f"task {item['title']!r}: active_dispatch assignment {item['assignment_id']!r} {why}")
        else:
            why = assignment_problem(item['assignment_id'], revision=item['revision'])
            if why:
                raise ValueError(f"task {item['title']!r}: blocked_by_dependency assignment {item['assignment_id']!r} "
                                 f"{why}; its wait is over — advance the task or name what still blocks it")


def _generic_action(action):
    return bool(_rb.call('progress', {'action': 'generic_action', 'text': action}))


def task_is_limit(task):
    return bool(_rb.call('progress', {'action': 'task_is_limit', 'task': task}))


def task_is_idle(task, running_assignment_ids=(), dependency_phases=None):
    return bool(_rb.invoke('progress', 'task_is_idle', task=task,
        running_assignment_ids=list(running_assignment_ids), dependency_phases=dict(dependency_phases or {})))


def idle_task_keys(head, running_assignment_ids=(), dependency_phases=None):
    return _rb.invoke('progress', 'idle_task_keys', tasks=head['board']['tasks'], keys=board_task_keys(head),
        running_assignment_ids=list(running_assignment_ids), dependency_phases=dict(dependency_phases or {}))


def _reconcile_work_phases(work, projected):
    if projected is None:
        return False
    res = _rb.invoke('progress', 'reconcile_work_phases', work=work, projected_rows=projected[0])
    work.clear(); work.update(res['work'])
    if res['projected_rows'] is not None:
        projected[0][:] = res['projected_rows']
    return bool(res['changed'])


def _idle_evidence_inputs(head, work, projected):
    res = _rb.invoke('progress', 'idle_evidence_inputs', head=head, work=work,
                     projected_rows=projected[0] if projected is not None else None)
    return set(res['running_assignment_ids']), res['dependency_phases']


def validate_board_call(arguments):
    _rb.invoke('mailbox_progress_ops', 'validate_board_call_rules',
        arguments=arguments, blocker_payloads=_BLOCKER_PAYLOAD_DICT, phase='pre_schema')
    validate_progress(arguments, 'progressToolCall')
    check_argument_alternatives('update_task_progress', arguments)
    _rb.invoke('mailbox_progress_ops', 'validate_board_call_rules',
        arguments=arguments, blocker_payloads=_BLOCKER_PAYLOAD_DICT, phase='post_schema')


def board_from_update(previous, arguments):
    return _rb.invoke('progress', 'board_from_update', previous=previous, arguments=arguments)


def board_texts(board):
    return _rb.call('progress', {'action': 'board_texts', 'board': board})


def _stored_translations(value, target):
    return _rb.invoke('progress', 'stored_translations', value=value, target=target)


def _translation(target, translations, board):
    return _rb.invoke('progress', 'build_translation', target=target, translations=dict(translations), board=board)


def board_task_keys(head):
    keys = head.get('taskKeys')
    if keys is not None:
        return list(keys)
    from lib.conversations.coordinator_task_history import title_key
    return [title_key(task['title']) for task in head['board']['tasks']]


def _head_key(owner, project):
    return _rb.invoke('progress', 'head_key', owner=int(owner), project=project)


def plan_from_board(board):
    return _rb.call('progress', {'action': 'plan_from_board', 'board': board})


def board_from_plan(previous, todos, explanation):
    return _rb.invoke('progress', 'board_from_plan', previous=previous, todos=list(todos), explanation=explanation)


class ProgressWriteUnconfirmed(StorageError):
    execution_started = None
    recovery = 'Read the current board with update_task_progress(read={}) before trying another update.'

    def __init__(self, code):
        super().__init__(code, 'The task board write could not be confirmed; ' + self.recovery)


class ProgressPostCommitError(ValueError):
    execution_started = True
    recovery = ('Read the current board with update_task_progress(read={}) before another update; '
                'reconcile the checklist and any incomplete follow-up with that board.')

    def __init__(self, revision, *, committed, scope=None):
        self.code = 'task_board_post_commit_failure' if committed else 'task_board_projection_failure'
        self.details = {'committed': committed}
        self.progress_view = {'coordinatorProgress': _board_hint(scope, {'revision': revision})} if committed and scope else None
        outcome = 'The task board update was committed' if committed else 'The task board was unchanged by this call'
        super().__init__(outcome + ', but completing its checklist or follow-up failed. ' + self.recovery)


def _fatal_progress_error(error):
    from concurrent.futures import CancelledError
    from lib.llm.llm_errors import AbortedError
    return isinstance(error, (AbortedError, CancelledError, MemoryError, RecursionError))


def _raise_board_completion_failure(error, revision, *, committed, scope=None):
    if _fatal_progress_error(error):
        raise error
    logger.error('[Coordinator] task board revision %s follow-up failed (committed=%s)', revision, committed, exc_info=True)
    raise ProgressPostCommitError(revision, committed=committed, scope=scope) from error


class CoordinatorTaskProgress:
    def __init__(self, owner, project, *, client=None, bindings=None, notify=None, clock=time.time,
                 arm=None, dispatch=None, starting_assignments=frozenset()):
        self.owner = require_user_id(owner, context='Coordinator task board')
        if not isinstance(project, str) or not project.strip() or len(project) > 4096:
            raise ValueError('Project path is required')
        self.project = normalize_project_path(project.strip())
        self.key = _head_key(self.owner, self.project)
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.bindings = bindings if bindings is not None else ProjectCoordinationRepository(self.owner, client=client)
        self.dispatch = dispatch if dispatch is not None else self._read_assignment
        self.starting_assignments = frozenset(starting_assignments)
        self.notify = notify if notify is not None else self._notify
        self.clock = clock
        self.arm = arm if arm is not None else self._arm

    def _scope(self):
        binding = self.bindings.read(self.project)
        if binding['availability'] != 'available':
            return None, binding
        return {'owner': self.owner, 'projectPath': self.project,
                'coordinatorId': binding['conversationId'], 'bindingRevision': binding['revision']}, binding

    def _head(self):
        row = self.client().query('record.get', {'namespace': POLICY['namespace'], 'key': self.key})
        if row is None:
            return None
        try:
            validate_progress(row['value'], 'progressHead', decoded=True)
            _rb.invoke('mailbox_progress_ops', 'validate_progress_head_integrity',
                row=row, owner=int(self.owner), project=self.project)
        except StorageError:
            raise
        except (KeyError, TypeError, ValueError) as exc:
            raise StorageError('database_integrity', 'Invalid Coordinator task board record') from exc
        return row

    def revision(self, binding):
        scope = {'owner': self.owner, 'projectPath': self.project,
                 'coordinatorId': binding['conversationId'], 'bindingRevision': binding['revision']}
        row = self._head()
        return row['value']['board']['revision'] if row is not None and row['value']['scope'] == scope else None

    def current(self):
        scope, binding = self._scope()
        if scope is None:
            return None, binding, None
        row = self._head()
        return scope, binding, (row['value'] if row and row['value']['scope'] == scope else None)

    def publish(self, scope, request, *, translation_target=None):
        validate_progress(scope, 'reportScope')
        validate_board_call(request)
        if 'read' in request:
            raise ValueError('a passive board read is not a publication')
        from lib.conversations.coordinator_board_rebase import guard_board_build
        opts = {'request': request, 'replacement': 'tasks' in request}
        if hasattr(self, '_model_observed_board'):
            opts['observed'] = self._model_observed_board
        build = guard_board_build(lambda prev: self._board_request(scope, prev, request), **opts)
        return self._publish(scope, build, translation_target, expected_revision=request.get('expected_revision'))

    def _board_request(self, scope, previous, request):
        board = board_from_update(previous, request)
        check_blockers(board['tasks'], (previous or {}).get('tasks', ()),
                       lambda aid, revision=None: self._assignment_problem(scope, aid, revision=revision))
        return board

    def _read_assignment(self, assignment_id):
        from lib.project_dispatch.continuation import assignment_execution_status
        from lib.project_dispatch.repository import DispatchContention, ProjectDispatchError, ProjectDispatchRepository
        repo = ProjectDispatchRepository(self.owner, self.project, client=self.client)
        row = repo.read_point(assignment_id)
        try:
            status = assignment_execution_status(repo, row)
        except DispatchContention:
            raise
        except ProjectDispatchError as error:
            raise StorageError('database_integrity', str(error)) from error
        return {**row, 'execution': {**(row.get('execution') or {}), 'status': status}}

    def _assignment_problem(self, scope, assignment_id, *, revision=None):
        from lib.project_dispatch.continuation import ACTIVE_ASSIGNMENT_STATUSES
        from lib.project_dispatch.repository import DispatchContention, ProjectDispatchError
        if assignment_id in self.starting_assignments:
            return None if revision is None else 'is still starting and has no stored grant revision to pin; name it after it lands'
        try:
            assignment = self.dispatch(assignment_id)
        except DispatchContention as error:
            raise ValueError(f'assignment {assignment_id!r} could not be read; retry after reading get_project_assignment') from error
        except ProjectDispatchError as error:
            return 'does not exist (' + str(error) + ')'
        except StorageError as error:
            raise ValueError(f'assignment {assignment_id!r} could not be read ({error.code}); read get_project_assignment and name a running one') from error
        return _rb.invoke('conversations_ext', 'assignment_problem_check',
            assignment=assignment, project=self.project, owner=int(self.owner),
            scope=scope, revision=revision, active_statuses=sorted(ACTIVE_ASSIGNMENT_STATUSES))

    def read_for_coordinator(self, scope, *, title=None):
        current, _, head = self.current()
        if current != scope:
            raise PermissionError('Coordinator binding changed')
        if head is None:
            return {'revision': 0, 'summary': None, 'tasks': [], 'taskKeys': []}
        return _rb.invoke('mailbox_progress_ops', 'filter_board_for_coordinator',
            board=head['board'], keys=board_task_keys(head), title=title)

    def publish_plan(self, scope, todos, explanation, *, translation_target=None, expected_revision=None):
        from lib.conversations.coordinator_board_rebase import guard_board_build
        validate_progress(scope, 'reportScope')
        build = guard_board_build(lambda prev: self._plan_request(scope, prev, todos, explanation), replacement=True)
        return self._publish(scope, build, translation_target, expected_revision=expected_revision)

    def ensure_task(self, scope, title, *, translation_target=None):
        validate_progress(scope, 'reportScope')
        current, _, head = self.current()
        if current != scope:
            raise PermissionError('Coordinator binding changed')
        if head is None:
            return {'key': None, 'board': None, 'changed': False}
        plan = _rb.invoke('mailbox_progress_ops', 'plan_ensure_task',
            board=head['board'], keys=board_task_keys(head), title=title)
        if plan['action'] in ('reuse', 'ambiguous'):
            return {'key': plan['key'], 'board': deepcopy(head['board']), 'changed': False}
        def build(prev):
            if prev is None or any(t['title'] == title and t['status'] in _OPEN_TASK_STATUSES for t in prev['tasks']):
                return None
            return {'summary': prev['summary'], 'tasks': [*prev['tasks'], {'title': title, 'status': 'in_progress'}]}
        published = self._publish(scope, build, translation_target)
        board = published['board']
        if board is None:
            return {'key': None, 'board': None, 'changed': False}
        post = _rb.invoke('mailbox_progress_ops', 'plan_ensure_task',
            board=board, keys=published.get('taskKeys') or board_task_keys({'board': board}), title=title)
        return {'key': post['key'] if post['action'] == 'reuse' else None, 'board': board, 'changed': published['changed']}

    def _plan_request(self, scope, previous, todos, explanation):
        board = board_from_plan(previous, todos, explanation)
        if board is not None:
            check_blockers(board['tasks'], (previous or {}).get('tasks', ()),
                           lambda aid, revision=None: self._assignment_problem(scope, aid, revision=revision),
                           require_pending=False)
        return board

    def _publish(self, scope, build, translation_target, *, expected_revision=None):
        from lib.conversations.coordinator_task_history import transcript_boards
        transcript, submission, last_error = [], None, None
        def read_transcript(sc):
            if not transcript:
                transcript.append(transcript_boards(sc))
            return transcript[0]
        for _ in range(POLICY['casAttempts']):
            try:
                current_scope = self._scope()[0]
            except Exception as error:
                if _fatal_progress_error(error):
                    raise
                if submission is not None:
                    raise ProgressWriteUnconfirmed(last_error.code) from error
                raise
            if current_scope != scope:
                if submission is not None:
                    raise ProgressWriteUnconfirmed(last_error.code) from last_error
                raise PermissionError('Coordinator binding changed')
            try:
                if submission is None:
                    head, version = self._prepare_write(scope, build, translation_target, read_transcript, expected_revision)
                    if version is None:
                        return {'board': deepcopy(head['board']) if head else None, 'changed': False,
                                'taskKeys': (head or {}).get('taskKeys')}
                    submission = ({'namespace': POLICY['namespace'], 'key': self.key, 'value': head,
                                   'expected_version': version}, 'coordinator-progress-cas:' + uuid.uuid4().hex)
                self.client(write=True).command('record.put', *submission)
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    if submission is not None:
                        raise ProgressWriteUnconfirmed(exc.code) from exc
                    raise
                last_error = exc
                if exc.code == 'database_conflict':
                    submission = None
                continue
            except Exception as exc:
                if _fatal_progress_error(exc):
                    raise
                if submission is not None:
                    raise ProgressWriteUnconfirmed('database_unavailable') from exc
                raise
            return self._published(scope, submission[0]['value'])
        if submission is not None:
            raise ProgressWriteUnconfirmed(last_error.code) from last_error
        raise StorageError('database_conflict', 'Task board changed concurrently; read it before retrying')

    def _prepare_write(self, scope, build, translation_target, read_transcript, expected_revision):
        from lib.conversations.coordinator_commitments import check_commitments, merge_commitments
        from lib.conversations.coordinator_task_history import index_committed_history, prepare_board_history
        row = self._head()
        original = row['value'] if row else None
        if original and original['scope']['bindingRevision'] > scope['bindingRevision']:
            raise PermissionError('Coordinator binding changed')
        current = original if original and original['scope'] == scope else None
        previous = current['board'] if current else None
        revision = previous['revision'] if previous else 0
        if expected_revision is not None and revision != expected_revision:
            from lib.conversations.coordinator_board_rebase import TaskBoardChanged
            raise TaskBoardChanged()
        request = build(previous)
        if request is None:
            return None, None
        validate_progress(request, 'progressRequest')
        _rb.call('progress', {'action': 'check_task_reasons', 'tasks': request['tasks']})
        if previous and previous['summary'] == request['summary'] and previous['tasks'] == request['tasks']:
            return current, None
        now_s = self.clock()
        now = int(now_s * 1000)
        check_commitments(previous, request, now=now_s)
        commitments = merge_commitments(previous, request, (current or {}).get('commitments'), now=now)
        board = {'revision': revision + 1, 'updatedAt': now, 'summary': request['summary'], 'tasks': deepcopy(request['tasks'])}
        head = {'scope': scope, 'board': board}
        if commitments:
            head['commitments'] = commitments
        if kept := _translation(translation_target, _stored_translations(current, translation_target) if current else {}, board):
            head['translation'] = kept
        index_committed_history(original, client=self.client)
        keys, delta = prepare_board_history(scope, previous, (current or {}).get('taskKeys'), board,
            client=self.client, read_transcript=read_transcript,
            translation=(current or {}).get('translation'), translation_target=translation_target)
        if keys is not None:
            head['taskKeys'] = keys
        if delta:
            head['historyDelta'] = delta
        return validate_progress(head, 'progressHead'), row['version'] if row else 0

    def _published(self, scope, head):
        from lib.conversations.coordinator_commitments import next_commitments
        from lib.conversations.coordinator_task_history import index_committed_history
        board = head['board']
        try:
            index_committed_history(head, client=self.client)
        except StorageError:
            logger.warning('[Coordinator] Committed task history awaits indexing', exc_info=True)
        self._hint()
        moment = next_commitments(board, head.get('commitments'), now=board['updatedAt'] / 1000)
        if moment is not None:
            self.arm(scope['owner'], scope, moment)
        return {'board': deepcopy(board), 'changed': True, 'taskKeys': head.get('taskKeys')}

    def mark_commitments_woken(self, scope, commitments, *, via, command_id, disposition):
        validate_progress(scope, 'reportScope')
        now = int(self.clock() * 1000)
        for _ in range(POLICY['casAttempts']):
            row = self._head()
            if row is None or row['value']['scope'] != scope:
                return False
            res = _rb.invoke('progress', 'mark_commitments_woken_pure',
                head=row['value'], commitments=list(commitments), now_ms=now, via=via,
                command_id=command_id, disposition=disposition)
            if not res['changed']:
                return False
            head = validate_progress(res['head'], 'progressHead')
            try:
                self.client(write=True).command('record.put', {
                    'namespace': POLICY['namespace'], 'key': self.key, 'value': head,
                    'expected_version': row['version']}, 'coordinator-commitment-wake:' + uuid.uuid4().hex)
                return True
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
        raise StorageError('database_conflict', 'Task board changed concurrently; wake not receipted')

    def _arm(self, owner, scope, moment):
        if moment is None:
            return
        from lib.conversations.coordinator_commitments import arm_due_commitments
        try:
            arm_due_commitments(owner, scope, moment)
        except Exception:
            logger.warning('[Commitments] due wake of %s not armed now; the next board write retries',
                           scope['coordinatorId'], exc_info=True)

    def untranslated_texts(self, scope, target):
        row = self._head()
        if row is None or row['value']['scope'] != scope:
            return []
        known = _stored_translations(row['value'], target)
        return [t for t in board_texts(row['value']['board']) if t not in known]

    def attach_translation(self, scope, target, texts):
        for _ in range(POLICY['casAttempts']):
            row = self._head()
            if row is None or row['value']['scope'] != scope:
                return False
            head = _rb.invoke('progress', 'attach_board_translation_pure',
                current_head=row['value'], scope=scope, target=target, texts=dict(texts))
            if head is None:
                return False
            validate_progress(head, 'progressHead')
            try:
                self.client(write=True).command('record.put', {
                    'namespace': POLICY['namespace'], 'key': self.key, 'value': head,
                    'expected_version': row['version']}, 'coordinator-progress-translation-cas:' + uuid.uuid4().hex)
                self._hint()
                return True
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
        raise StorageError('database_conflict', 'Task board changed concurrently; translation not attached')

    def read(self, *, principal=None, cancelled=None):
        from lib.identity import PrincipalContext
        from lib.project_dispatch.service import HistoryBuildCancelled
        from .coordinator_evidence_witness import EvidenceWitness, verify_witnesses
        from .coordinator_progress_evidence import read_progress_evidence
        from .coordinator_work_evidence import read_evidence, unknown_evidence
        cancelled = cancelled or (lambda: False)
        def check():
            if cancelled():
                raise HistoryBuildCancelled('Coordinator board read requester disconnected')
        check()
        allowed = (isinstance(principal, PrincipalContext) and principal.kind == 'user'
                   and principal.owner_user_id == self.owner and principal.has_scope('chat'))
        w = EvidenceWitness() if allowed else None
        aw = EvidenceWitness() if allowed else None
        pw = EvidenceWitness(sources=(w, aw)) if allowed else None
        scope, binding = self._scope()
        check()
        result = {'projectPath': self.project, 'conversationId': binding['conversationId'],
                  'bindingRevision': binding['revision'], 'board': None, 'workEvidence': unknown_evidence()}
        if scope is not None:
            row = self._head()
            check()
            if row and row['value']['scope'] == scope:
                val = row['value']
                result['board'] = deepcopy(val['board'])
                for k in ('translation', 'commitments'):
                    if val.get(k) if k == 'commitments' else k in val:
                        result[k] = deepcopy(val[k])
                keys = board_task_keys(val)
                result['taskKeys'] = keys
                if allowed:
                    result['workEvidence'] = read_evidence(self.owner, self.project, scope, val, client=self.client,
                        bindings=self.bindings, principal=principal, witness=w, additional_witness=aw, cancelled=cancelled)
                check()
                projected = None
                try:
                    projected = read_progress_evidence(self.owner, self.project, scope, val, client=self.client,
                        bindings=self.bindings, work_evidence=result['workEvidence'], hydrate=allowed,
                        tenant_id=principal.tenant_id if allowed else None, witness=pw, cancelled=cancelled)
                except HistoryBuildCancelled:
                    raise
                except Exception:
                    logger.debug('Task-board progress evidence unavailable', exc_info=True)
                check()
                cur_scope, _ = self._scope()
                cur_head = self._head()
                stable = cur_scope == scope and cur_head is not None and cur_head['version'] == row['version']
                lv = ov = pv = True
                if stable and w is not None:
                    check()
                    work = result['workEvidence']
                    older_rows = [it for g in (work.get('additionalRequests') or ()) for it in (g.get('rows') or ())]
                    lv, ov, pv = verify_witnesses(w, aw, pw)
                    lv = lv and w.covers({'rows': work['rows']})
                    ov = ov and aw.covers({'rows': older_rows})
                fin = _rb.invoke('mailbox_progress_ops', 'finalize_progress_read_state',
                    head=val, task_keys=keys, stable=stable, evidence_allowed=allowed,
                    latest_valid=lv, older_valid=ov, progress_valid=pv, has_witness=w is not None,
                    work_evidence=result['workEvidence'], projected_rows=projected[0] if projected is not None else None)
                result['workEvidence'] = fin['workEvidence']
                if stable:
                    if fin['idleTaskKeys'] is not None:
                        result['idleTaskKeys'] = fin['idleTaskKeys']
                    if projected is not None:
                        result['progressEvidence'] = fin['projected_rows']
                        result['stalledTaskKeys'], result['unverifiedTaskKeys'] = projected[1], projected[2]
        return validate_progress(result, 'progressState')

    def _hint(self):
        try:
            self.notify()
        except Exception:
            logger.debug('Coordinator task board push unavailable', exc_info=True)

    def _notify(self):
        from lib.agent_core.push import push_event
        push_event('project', project_channel_key(self.project),
                   {'projectKey': self.project, 'kind': 'coordinator_progress'}, user_id=self.owner)


class ProgressReceipt(str):
    def __new__(cls, text, view):
        res = super().__new__(cls, text)
        res.progress_view = view
        return res


def _board_hint(scope, board):
    return {'projectPath': scope['projectPath'], 'conversationId': scope['coordinatorId'],
            'bindingRevision': scope['bindingRevision'], 'revision': board['revision']}


def progress_view(scope, board, state):
    from lib.tools.todo import public_todo_state
    state = public_todo_state(state)
    return {'todos': deepcopy(state['todos']), 'todoState': state, 'coordinatorProgress': _board_hint(scope, board)}


def coordinator_board_scope(task):
    from lib.llm.llm_errors import AbortedError
    from lib.tasks_pkg.coordinator_policy import coordinator_scope, coordinator_tool_ceiling
    try:
        scope = coordinator_scope(task)
        if not scope or 'update_task_progress' not in coordinator_tool_ceiling(scope, task):
            return None
    except AbortedError:
        raise
    except Exception:
        logger.warning('[Coordinator] task board role lookup failed; task=%s keeps its own checklist',
                       task.get('id'), exc_info=True)
        return None
    return {'owner': scope['user_id'], 'projectPath': scope['project_path'],
            'coordinatorId': scope['conversation_id'], 'bindingRevision': scope['binding_revision']}


def _translate(task, scope, publish):
    from lib.conversations.coordinator_progress_translation import progress_translation_target, schedule_progress_translation
    target = progress_translation_target(task, scope)
    published = publish(target)
    if target is not None and published['board'] is not None:
        schedule_progress_translation(scope['owner'], scope['projectPath'], scope, target)
    return published


def _starting_assignment_ids(task, scope):
    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    from . import coordinator_births
    try:
        live = coordinator_scope(task)
    except Exception:
        return frozenset()
    if (not live or live['user_id'] != scope['owner']
            or normalize_project_path(live['project_path']) != scope['projectPath']
            or live['conversation_id'] != scope['coordinatorId']
            or live['binding_revision'] != scope['bindingRevision']):
        return frozenset()
    return frozenset(r['assignment_id'] for r in coordinator_births.rows(task, exclude=()) if r['status'] == 'starting')


class _BoardToolProgress(CoordinatorTaskProgress):
    def _published(self, scope, head):
        try:
            return super()._published(scope, head)
        except Exception as error:
            _raise_board_completion_failure(error, head['board']['revision'], committed=True, scope=scope)


def publish_task_board(task, scope, request, *, runtime_context=None):
    from lib.conversations.coordinator_board_rebase import (
        check_replacement_removals, remember_board_snapshot, visible_board_snapshot)
    from lib.tools.todo import adopt_todo_projection, todo_lock, todo_state_from_task
    starting = _starting_assignment_ids(task, scope)
    with todo_lock(task):
        todo_state_from_task(task)
        snapshot = visible_board_snapshot(task, scope, runtime_context)
        request = dict(request)
        validate_board_call(request)
        if 'tasks' in request:
            check_replacement_removals(snapshot, request)
            request['expected_revision'] = snapshot['revision'] if snapshot else 0
        published = None
        def publish(target):
            nonlocal published
            prog = _BoardToolProgress(scope['owner'], scope['projectPath'], starting_assignments=starting)
            if snapshot is not None and 'changes' in request:
                prog._model_observed_board = snapshot['board']
            published = prog.publish(scope, request, translation_target=target)
            return published
        try:
            published = _translate(task, scope, publish)
            plan = plan_from_board(published['board'])
            state = adopt_todo_projection(task, plan['todos'], plan['explanation'],
                binding_revision=scope['bindingRevision'], revision=published['board']['revision'])
            if 'tasks' in request:
                remember_board_snapshot(task, scope, published['board'], runtime_context)
            elif snapshot is not None:
                known, board = board_from_update(snapshot['board'], request), published['board']
                if known['summary'] == board['summary'] and known['tasks'] == board['tasks']:
                    known = board
                else:
                    known['revision'] = snapshot['revision']
                    known['updatedAt'] = (snapshot['board'] or {}).get('updatedAt', 0)
                remember_board_snapshot(task, scope, known, runtime_context)
        except Exception as error:
            if published is None:
                raise
            _raise_board_completion_failure(error, published['board']['revision'], committed=published['changed'], scope=scope)
    return published, state


def delegation_board_task(task, scope, title, *, client=None, bindings=None):
    from lib.tools.todo import adopt_todo_projection, todo_lock
    prog = CoordinatorTaskProgress(scope['owner'], scope['projectPath'], client=client, bindings=bindings,
                                   starting_assignments=_starting_assignment_ids(task, scope))
    try:
        with todo_lock(task):
            published = _translate(task, scope, lambda t: prog.ensure_task(scope, title, translation_target=t))
            if published['board'] is not None and published['changed']:
                plan = plan_from_board(published['board'])
                adopt_todo_projection(task, plan['todos'], plan['explanation'],
                    binding_revision=scope['bindingRevision'], revision=published['board']['revision'])
            return published['key']
    except ProgressWriteUnconfirmed:
        key = _open_task_key(prog, scope, title)
        logger.warning('[Coordinator] delegation board row %r unconfirmed; read back %s', title, key)
        return key
    except (PermissionError, ValueError, StorageError) as error:
        logger.warning('[Coordinator] delegation board row %r not registered (%s); board coverage is unknown', title, error)
        return None


def _open_task_key(progress, scope, title):
    try:
        current, _, head = progress.current()
    except Exception:
        return None
    if current != scope or head is None:
        return None
    plan = _rb.invoke('mailbox_progress_ops', 'plan_ensure_task',
        board=head['board'], keys=board_task_keys(head), title=title)
    return plan['key'] if plan['action'] == 'reuse' else None


def _replaceable_delegation_blocker(progress, scope, blocker):
    res = _rb.invoke('mailbox_progress_ops', 'classify_replaceable_blocker', blocker=blocker)
    if res['decision'] != 'check_dispatch':
        return res['decision'] == 'replace'
    try:
        return progress._assignment_problem(scope, res['assignment_id'], revision=res['revision']) is not None
    except ValueError:
        return False


def assign_delegation_task(task, scope, title, assignment_id, *, task_keys=None,
                           client=None, bindings=None, dispatch=None):
    from lib.tools.todo import adopt_todo_projection, todo_lock
    prog = CoordinatorTaskProgress(scope['owner'], scope['projectPath'], client=client, bindings=bindings,
        starting_assignments=_starting_assignment_ids(task, scope), dispatch=dispatch)
    try:
        current, _, head = prog.current()
        if current != scope or head is None:
            return False
        candidates = _rb.invoke('conversations_ext', 'delegation_task_candidates',
            tasks=head['board']['tasks'], keys=board_task_keys(head),
            task_keys=list(task_keys) if task_keys else None, title=title, assignment_id=assignment_id)
        target_blocker = {'kind': 'active_dispatch', 'assignmentId': assignment_id}
        changes = [{'title': r['title'], 'status': 'in_progress', 'blocker': target_blocker}
                   for r in candidates if _replaceable_delegation_blocker(prog, scope, r.get('blocker'))]
        if not changes:
            return False
        with todo_lock(task):
            published = _translate(task, scope, lambda t: prog.publish(scope, {'changes': changes}, translation_target=t))
            if published['changed']:
                plan = plan_from_board(published['board'])
                adopt_todo_projection(task, plan['todos'], plan['explanation'],
                    binding_revision=scope['bindingRevision'], revision=published['board']['revision'])
            return True
    except (PermissionError, ValueError, StorageError) as error:
        logger.warning('[Coordinator] delegation row %r not bound to %s (%s); the assignment keeps its board key',
                       title, assignment_id, error)
        return False


def plan_publication(task, *, round_entry=None):
    scope = coordinator_board_scope(task)
    if scope is None:
        return None
    def publish(state):
        from lib.conversations.coordinator_board_rebase import (
            check_checklist_removals, remember_board_snapshot, visible_board_snapshot)
        from lib.tools.todo import board_todo_state, todo_state_from_task
        starting = _starting_assignment_ids(task, scope)
        snapshot = visible_board_snapshot(task, scope, round_entry)
        check_checklist_removals(snapshot, state['todos'])
        expected, published = (snapshot['revision'] if snapshot else 0), None
        def write(target):
            nonlocal published
            published = _BoardToolProgress(scope['owner'], scope['projectPath'], starting_assignments=starting).publish_plan(
                scope, state['todos'], state['explanation'], translation_target=target, expected_revision=expected)
            return published
        try:
            published = _translate(task, scope, write)
            if published['board'] is None:
                return {}
            board = published['board']
            plan = plan_from_board(board)
            projected = board_todo_state(todo_state_from_task(task), plan['todos'], plan['explanation'],
                binding_revision=scope['bindingRevision'], revision=board['revision'])
            remember_board_snapshot(task, scope, board, round_entry)
            return {'note': 'The user sees it as the task board above this chat.',
                    'coordinatorProgress': _board_hint(scope, board), 'projectedState': projected}
        except (ProgressWriteUnconfirmed, ProgressPostCommitError):
            raise
        except Exception as error:
            if published is not None and published['board'] is not None:
                _raise_board_completion_failure(error, published['board']['revision'], committed=published['changed'], scope=scope)
            if isinstance(error, PermissionError):
                raise ValueError(f'{error}; start a new authorized turn') from error
            if isinstance(error, StorageError):
                raise ValueError(f'could not confirm the task board update ({error}); read it before retrying') from error
            if isinstance(error, ValueError):
                raise ValueError(f'this checklist is the task board shown to the user, and {error}') from error
            raise
    return publish
