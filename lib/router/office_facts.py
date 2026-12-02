"""Office facts: the owner's team facts as one snapshot plus ordered deltas (Rust cutover)."""
from __future__ import annotations

from dataclasses import dataclass, field
import json
import threading
import time
import uuid

from lib.agent_core.model_context_revision import model_context_revision
from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id
from lib.log import get_logger

logger = get_logger(__name__)

CONTRACT = 'tofu.office-facts/v1'
CHANNEL = 'office'
TASK = '__office__'
SOURCES = ('busy', 'reports', 'decisions', 'documents', 'boards', 'alarms')
_ATTEMPT_TASK = 'conversation-attempt:'
_ADMISSION = '_projectDispatchAdmission'
_RESULT_PLACEMENT = ('conversationId', 'attemptId', 'projectPath', 'assignmentId', 'coordinatorId')
CONVERSATION_LIST_MAXIMUM = 10_000


class OfficeFactsClosed(RuntimeError):
    """The feed stopped with its application; no snapshot is served."""


def _client():
    from lib.storage import get_storage_client
    return get_storage_client()


class StoragePorts:
    """Production reads and delivery; every read names its owner explicitly."""

    def running(self, owner: int) -> dict[str, str]:
        from lib.tasks_pkg.manager import running_conversation_tasks
        return running_conversation_tasks(user_id=owner)

    def placement(self, owner: int, conversation_id: str, task_id: str) -> dict:
        if not task_id.startswith(_ATTEMPT_TASK):
            return {}
        attempt_id = task_id[len(_ATTEMPT_TASK):]
        from lib.turn_lifecycle import get_attempt
        attempt = get_attempt(attempt_id, user_id=owner, include_execution_config=True)
        placement = {'attemptId': attempt_id}
        if attempt.get('conversationId') != conversation_id:
            return placement
        config = attempt.get('config') or {}
        if isinstance(config.get('projectPath'), str) and config['projectPath']:
            placement['projectPath'] = config['projectPath']
        admission = config.get(_ADMISSION)
        if (isinstance(admission, dict) and admission.get('owner') == owner
                and admission.get('recipientId') == conversation_id):
            from lib.project_dispatch.repository import ProjectDispatchRepository
            row = ProjectDispatchRepository(owner, admission['projectPath']).read_point(
                admission['assignmentId'])
            placement.update(projectPath=admission['projectPath'],
                             assignmentId=admission['assignmentId'],
                             coordinatorId=row['request']['coordinatorId'])
        return placement

    def attempt_status(self, owner: int, attempt_id: str) -> str:
        from lib.turn_lifecycle import get_attempt
        return get_attempt(attempt_id, user_id=owner)['status']

    def changed_conversations(self, owner: int, since_ms: int | None) -> tuple[list[tuple[str, int]], bool]:
        from lib.conversations.repository import ConversationRepository
        limit = 1 if since_ms is None else CONVERSATION_LIST_MAXIMUM
        rows = ConversationRepository().list(
            user_id=owner, include_messages=False, settings_keys=[], limit=limit,
            **({} if since_ms is None else {'updated_at_gte': since_ms}))
        changed = [(row.metadata['id'], int(row.metadata['updated_at'])) for row in rows]
        return changed, since_ms is None or len(changed) < limit

    def leads(self, owner: int) -> list[dict]:
        from lib.conversations.project_coordination import NAMESPACE
        from lib.project_dispatch.history import PAGE_ROWS
        from lib.router.watchdog.binding import is_watchdog_location
        prefix, after, leads = f'{owner}:', '', []
        while True:
            rows = _client().query('record.list', {'namespace': NAMESPACE, 'prefix': prefix,
                                                   'after_key': after, 'limit': PAGE_ROWS})
            for row in rows:
                value = row['value']
                if value.get('user_id') == owner and value.get('conversationId'):
                    leads.append({'conversationId': value['conversationId'],
                                  'projectPath': value['projectPath'], 'revision': int(row['version']),
                                  'watchdog': is_watchdog_location(owner, value['projectPath'])})
            if len(rows) < PAGE_ROWS:
                return leads
            after = rows[-1]['key']

    def questions(self, owner: int, lead: dict) -> list[dict]:
        from lib.router.proactive.questions import open_questions
        found = []
        for question in open_questions(owner, coordinator_id=lead['conversationId']):
            fact = {'turnId': question['turnId'], 'guidanceId': question['guidanceId'],
                    'blocking': bool(question.get('blocking'))}
            if type(question.get('ordinal')) is int:
                fact['ordinal'] = question['ordinal']
            found.append(fact)
        return found

    def board(self, owner: int, lead: dict) -> int | None:
        from lib.conversations.coordinator_progress import CoordinatorTaskProgress
        return CoordinatorTaskProgress(owner, lead['projectPath']).revision(lead)

    def alarms(self, owner: int) -> list[dict]:
        from lib.router.watchdog.signals import FaultSignals
        signals, cursor, found = FaultSignals(owner), None, []
        while True:
            page = signals.open_page(cursor)
            found += [{'signalId': signal['signalId'], 'conversationId': signal['subject'].get('conversationId') or ''}
                      for signal in page['signals']]
            cursor = page['next_cursor']
            if not cursor:
                return found

    def report(self, owner: int, lead: dict) -> dict | None:
        from lib.conversations.coordinator_reports import CoordinatorReports
        return CoordinatorReports(owner, lead['projectPath']).latest(lead)

    def report_messages(self, owner: int, lead: dict, known_version):
        from lib.conversations.project_messages import ProjectMailbox
        version, pending = ProjectMailbox(owner, lead['projectPath'], lead['conversationId']).observe()
        if version == known_version:
            return version, None
        return version, [message for message in pending if message['kind'] == 'report']

    def result(self, owner: int, placement: dict) -> dict | None:
        from lib.project_dispatch.repository import ProjectDispatchRepository
        row = ProjectDispatchRepository(owner, placement['projectPath']).read_point(placement['assignmentId'])
        if row['request']['recipientId'] != placement['conversationId']:
            return None
        return self._unreviewed(owner, row, placement['attemptId'])

    def review(self, owner: int, fact: dict) -> dict | None:
        from lib.project_dispatch.repository import ProjectDispatchRepository
        row = ProjectDispatchRepository(owner, fact['projectPath']).read_point(fact['assignmentId'])
        association = row['execution']
        if row['grant']['revoked'] or association is None or association['attemptId'] != fact['attemptId']:
            return {'decision': 'withdrawn'}
        if row['review'] is not None and row['review']['resultRevision'] >= fact['revision']:
            return {'decision': row['review']['decision'], 'resultRevision': row['review']['resultRevision']}
        return None

    def newest_results(self, owner: int, lead: dict, running: frozenset) -> tuple[list[dict], list[dict]]:
        from lib.project_dispatch.repository import ProjectDispatchRepository
        unreviewed, accepted = [], []
        for row in ProjectDispatchRepository(owner, lead['projectPath']).history_page(None)['rows']:
            request, association, review = row['request'], row['execution'], row['review']
            if (row['grant']['revoked'] or request['coordinatorId'] != lead['conversationId']
                    or request.get('profile', {}).get('mode') == 'coordinator'):
                continue
            if review is not None:
                if review['decision'] == 'accept':
                    accepted.append({'conversationId': request['recipientId'], 'projectPath': request['projectPath'],
                                     'assignmentId': row['id'], 'coordinatorId': request['coordinatorId'],
                                     'revision': review['resultRevision']})
                continue
            if association is None or association['attemptId'] in running:
                continue
            result = self._unreviewed(owner, row, association['attemptId'])
            if result is not None:
                unreviewed.append(result)
        return unreviewed, accepted

    @staticmethod
    def _unreviewed(owner: int, row: dict, attempt_id: str) -> dict | None:
        from lib.turn_lifecycle import get_attempt, get_turn
        association, request = row['execution'], row['request']
        if (row['grant']['revoked'] or row['review'] is not None or association is None
                or association['attemptId'] != attempt_id):
            return None
        turn = get_turn(request['recipientId'], association['turnId'], user_id=owner, include_projection=False)
        status = (turn.get('status') if turn.get('currentAttemptId') == attempt_id
                  else get_attempt(attempt_id, user_id=owner).get('status'))
        if status != 'completed':
            return None
        return {'conversationId': request['recipientId'], 'attemptId': attempt_id,
                'projectPath': request['projectPath'], 'assignmentId': row['id'],
                'coordinatorId': request['coordinatorId'], 'turnId': association['turnId'],
                'ordinal': turn['ordinal'], 'revision': model_context_revision(turn)}

    def publish(self, owner: int, frame: dict) -> None:
        from lib.agent_core.push import push_event
        push_event(CHANNEL, TASK, frame, user_id=owner)

    def subscribed(self, owner: int) -> bool:
        from lib.agent_core.push import hub
        return hub.has_subscriber(CHANNEL, owner)


@dataclass
class _Dirty:
    gap: bool = False
    conversations: set[str] = field(default_factory=set)
    projects: set[str] = field(default_factory=set)
    catch_up: bool = False


@dataclass
class _Owner:
    owner: int
    stream_id: str
    seq: int = 0
    built: bool = False
    held: bool = True
    facts: dict[str, dict] = field(default_factory=dict)
    groups: dict[str, frozenset] = field(default_factory=dict)
    coverage: dict[str, str] = field(default_factory=lambda: dict.fromkeys(SOURCES, 'unsupported'))
    placements: dict[str, dict] = field(default_factory=dict)
    leads: list[dict] = field(default_factory=list)
    mailbox_versions: dict[str, int] = field(default_factory=dict)
    parked: bool = False
    missed_projects: set[str] = field(default_factory=set)
    terminal_tasks: set[str] = field(default_factory=set)
    suspects: dict[str, str] = field(default_factory=dict)
    watermark: int | None = None
    watermark_ids: frozenset = frozenset()
    pass_lock: threading.Lock = field(default_factory=threading.Lock)


def _report_fact(lead: dict, pointer: dict) -> dict:
    return _rust('router.office_facts.report_fact', {'lead': lead, 'pointer': pointer})['fact']


def _message_fact(lead: dict, message: dict) -> dict:
    return _rust('router.office_facts.message_fact', {'lead': lead, 'message': message})['fact']


def _result_fact(result: dict) -> dict:
    return _rust('router.office_facts.result_fact', {'result': result})['fact']


def _document_fact(result: dict) -> dict:
    return _rust('router.office_facts.document_fact', {'result': result})['fact']


def _question_fact(lead: dict, question: dict) -> dict:
    return _rust('router.office_facts.question_fact', {'lead': lead, 'question': question})['fact']


def _board_fact(lead: dict, revision: int) -> dict:
    return _rust('router.office_facts.board_fact', {'lead': lead, 'revision': revision})['fact']


class OfficeFacts:
    """Per-process owner baselines, one pass thread and the ordered frame publisher."""

    def __init__(self, ports=None):
        self._ports = ports if ports is not None else StoragePorts()
        self._lock = threading.Condition()
        self._owners: dict[int, _Owner] = {}
        self._dirty: dict[int, _Dirty] = {}
        self._boot = uuid.uuid4().hex[:16]
        self._generation = 0
        self._thread: threading.Thread | None = None
        self._passing = False
        self._closed = False
        self._stats = {'passes': 0, 'frames': 0, 'frameBytes': 0, 'passSeconds': 0.0,
                       'passCpuSeconds': 0.0}

    def snapshot(self, owner: int) -> dict:
        owner = require_user_id(owner, context='office facts')
        with self._lock:
            if self._closed:
                raise OfficeFactsClosed('Office facts are stopping')
            state = self._activate_locked(owner)
            state.held = True
        if not state.built or state.parked:
            with state.pass_lock:
                if self._current(state):
                    with self._lock:
                        catch_up = self._take_catch_up_locked(state)
                    if not state.built:
                        self._pass(state, _Dirty(gap=True))
                    elif catch_up is not None:
                        self._catch_up(state, catch_up)
        with self._lock:
            self._schedule_locked()
            return {'contract': CONTRACT, 'streamId': state.stream_id, 'seq': state.seq,
                    'facts': [dict(state.facts[key]) for key in sorted(state.facts)],
                    'coverage': dict(state.coverage)}

    def observe_scopes(self, scopes: list[dict] | None) -> None:
        with self._lock:
            if self._closed:
                return
            if scopes is None:
                for owner, state in self._owners.items():
                    if not state.parked:
                        self._dirty.setdefault(owner, _Dirty()).gap = True
            else:
                for scope in scopes:
                    owner = scope.get('userId')
                    state = self._owners.get(owner)
                    if state is None:
                        if not (type(owner) is int and owner > 0 and self._ports.subscribed(owner)):
                            continue
                        self._activate_locked(owner).held = False
                    elif state.parked and not self._ports.subscribed(owner):
                        continue
                    self._dirty.setdefault(owner, _Dirty()).conversations.add(scope.get('conversationId'))
            self._schedule_locked()

    def observe_publication(self, channel: str, _task_id: str, payload: dict) -> None:
        if channel != 'project':
            return
        try:
            owner = int(payload.get('_ownerUserId'))
        except (TypeError, ValueError):
            return
        project = payload.get('projectKey') or payload.get('projectPath')
        with self._lock:
            state = self._owners.get(owner)
            if self._closed or state is None or not isinstance(project, str):
                return
            if state.parked:
                state.missed_projects.add(project)
                return
            self._dirty.setdefault(owner, _Dirty()).projects.add(project)
            self._schedule_locked()

    def wait_idle(self, timeout: float) -> bool:
        with self._lock:
            return self._lock.wait_for(
                lambda: self._closed or not (self._dirty or self._passing or self._suspected_locked()), timeout)

    def _suspected_locked(self) -> bool:
        return any(self._settling(state) for state in self._owners.values())

    @staticmethod
    def _settling(state: _Owner) -> bool:
        return bool(state.suspects) and not state.parked

    def stats(self) -> dict:
        with self._lock:
            return {**self._stats, 'owners': len(self._owners),
                    'parked': sum(state.parked for state in self._owners.values()),
                    'facts': sum(len(state.facts) for state in self._owners.values())}

    def close(self) -> None:
        with self._lock:
            self._closed = True
            self._dirty.clear()
            self._lock.notify_all()
            thread = self._thread
        if thread is not None and thread is not threading.current_thread():
            thread.join()

    def _schedule_locked(self) -> None:
        if not (self._dirty or self._suspected_locked()):
            return
        if self._thread is None:
            self._thread = threading.Thread(target=self._run, name='office-facts', daemon=True)
            self._thread.start()
        self._lock.notify_all()

    def _activate_locked(self, owner: int) -> _Owner:
        state = self._owners.get(owner)
        if state is None:
            self._generation += 1
            state = _Owner(owner, f'{self._boot}:{self._generation}')
            self._owners[owner] = state
        return state

    def _park_locked(self, state: _Owner, dirty: _Dirty) -> None:
        state.parked = True
        state.missed_projects |= dirty.projects

    def _take_catch_up_locked(self, state: _Owner) -> _Dirty | None:
        if not state.parked:
            return None
        state.parked = False
        dirty = _Dirty(gap=True, projects=state.missed_projects, catch_up=True)
        state.missed_projects = set()
        return dirty

    def _catch_up(self, state: _Owner, dirty: _Dirty) -> None:
        try:
            self._pass(state, dirty)
        except BaseException:
            with self._lock:
                self._park_locked(state, dirty)
            raise

    def _current(self, state: _Owner) -> bool:
        with self._lock:
            return not self._closed and self._owners.get(state.owner) is state

    def _run(self) -> None:
        while True:
            owner = None
            with self._lock:
                while not self._dirty and not self._closed and not self._suspected_locked():
                    self._lock.wait()
                if self._closed:
                    return
                if self._dirty:
                    owner = next(iter(self._dirty))
                    dirty = self._dirty.pop(owner)
                    state = self._owners.get(owner)
                    if state is None:
                        continue
                    if not state.held and not self._ports.subscribed(owner):
                        self._park_locked(state, dirty)
                        continue
                    catch_up = self._take_catch_up_locked(state)
                    if catch_up is not None:
                        catch_up.conversations |= dirty.conversations
                        catch_up.projects |= dirty.projects
                        dirty = catch_up
                    state.held = False
                else:
                    dirty, state = None, next(state for state in self._owners.values() if self._settling(state))
                    owner = state.owner
                self._passing = True
            try:
                with state.pass_lock:
                    if self._current(state):
                        if dirty is None:
                            self._settle(state)
                        else:
                            (self._catch_up if dirty.catch_up else self._pass)(state, dirty)
            except Exception:
                logger.warning('[OfficeFacts] pass failed for owner %s', owner, exc_info=True)
            finally:
                with self._lock:
                    self._passing = False
                    self._lock.notify_all()

    def _settle(self, state: _Owner) -> None:
        settled = False
        while True:
            with self._lock:
                if self._dirty or self._closed or not state.suspects:
                    break
                conversation_id = next(iter(state.suspects))
                task_id = state.suspects.pop(conversation_id)
            ok, status = self._read(state.owner, 'attempt', self._ports.attempt_status,
                                    task_id[len(_ATTEMPT_TASK):])
            if ok and status not in ('pending', 'running'):
                state.terminal_tasks.add(task_id)
                settled = True
        if settled:
            self._pass(state, _Dirty())

    def _committed(self, state: _Owner, dirty: _Dirty) -> tuple[set[str], bool]:
        committed = set(dirty.conversations)
        if state.built and not dirty.gap:
            return committed, False
        ok, answer = self._read(state.owner, 'changed conversations', self._ports.changed_conversations,
                                state.watermark)
        if not ok:
            return committed, True
        rows, complete = answer
        res = _rust('router.office_facts.advance_watermark', {
            'committed': [c for c in committed if isinstance(c, str)],
            'rows': [[cid, int(ts)] for cid, ts in rows],
            'complete': bool(complete),
            'built': bool(state.built),
            'watermark': state.watermark,
            'watermark_ids': list(state.watermark_ids),
        })
        state.watermark = res['watermark']
        state.watermark_ids = frozenset(res['watermark_ids'])
        return set(res['committed']), bool(res['everything'])

    def _pass(self, state: _Owner, dirty: _Dirty) -> None:
        started, cpu = time.perf_counter(), time.thread_time()
        groups: dict[str, dict[str, dict]] = {}
        coverage: dict[str, str] = {}
        committed, everything = self._committed(state, dirty)
        ended, running = self._busy_pass(state, committed, everything, groups, coverage)
        self._lead_pass(state, dirty, committed, everything, ended, running, groups, coverage)
        self._commit(state, groups, coverage)
        with self._lock:
            self._stats['passes'] += 1
            self._stats['passSeconds'] += time.perf_counter() - started
            self._stats['passCpuSeconds'] += time.thread_time() - cpu

    def _read(self, owner: int, what: str, read, *args):
        try:
            return True, read(owner, *args)
        except Exception:
            logger.warning('[OfficeFacts] %s unreadable for owner %s', what, owner, exc_info=True)
            return False, None

    def _busy_pass(self, state: _Owner, committed: set[str], everything: bool, groups: dict,
                   coverage: dict) -> tuple[list[dict], frozenset]:
        ok, raw_running = self._read(state.owner, 'running attempts', self._ports.running)
        coverage['busy'] = 'complete' if ok else 'unavailable'
        if not ok:
            return [], frozenset()
        step = _rust('router.office_facts.busy_step', {
            'running': raw_running,
            'terminal_tasks': list(state.terminal_tasks),
            'suspects': state.suspects,
            'committed': [c for c in committed if isinstance(c, str)],
            'everything': everything,
        })
        state.terminal_tasks = set(step['terminal_tasks'])
        running = step['running']
        with self._lock:
            state.suspects = step['suspects']
        for conversation_id, task_id in running.items():
            if task_id not in state.placements:
                try:
                    state.placements[task_id] = self._ports.placement(state.owner, conversation_id, task_id)
                except Exception:
                    logger.debug('[OfficeFacts] placement unreadable for %s', task_id, exc_info=True)
        live = set(running.values())
        for task_id in [tid for tid in state.placements if tid not in live]:
            del state.placements[task_id]
        previous = [state.facts[key] for key in sorted(state.groups.get('busy', ()))]
        built = _rust('router.office_facts.build_busy_facts', {
            'running': running, 'placements': state.placements, 'previous': previous,
        })
        groups['busy'] = built['facts']
        return built['ended'], frozenset(step['running_attempts'])

    def _lead_pass(self, state: _Owner, dirty: _Dirty, committed: set[str], everything: bool,
                   ended: list[dict], running: frozenset, groups: dict, coverage: dict) -> None:
        baseline = not state.built
        owner = state.owner
        ok, leads = self._read(owner, 'leads', self._ports.leads)
        if not ok:
            for name in ('reports', 'decisions', 'documents', 'boards', 'alarms'):
                coverage[name] = 'unavailable'
            return
        state.leads = leads
        ids = {lead['conversationId'] for lead in leads}
        for group in state.groups:
            kind, _, lead_id = group.partition(':')
            if kind in ('report', 'message', 'question', 'board') and lead_id not in ids:
                groups[group] = {}
        touched = [lead for lead in leads if everything or lead['conversationId'] in committed
                   or lead['projectPath'] in dirty.projects]
        reports_ok = self._report_heads(state, touched, leads, baseline, groups)
        decisions_ok, boards_ok = self._questions_and_boards(state, touched, groups)
        results, results_ok, documents = self._results(state, leads, touched, baseline, dirty.catch_up, ended,
                                                       running)
        groups['results'] = results
        groups['documents'] = documents
        coverage['reports'] = 'newest_page' if reports_ok and results_ok else 'unavailable'
        coverage['documents'] = 'newest_page' if results_ok else 'unavailable'
        coverage['decisions'] = 'complete' if decisions_ok else 'unavailable'
        coverage['boards'] = 'complete' if boards_ok else 'unavailable'
        watchdog = next((lead for lead in leads if lead.get('watchdog')), None)
        if everything or (watchdog and watchdog['conversationId'] in committed):
            ok, alarms = self._read(owner, 'Watchdog signals', self._ports.alarms)
            coverage['alarms'] = 'complete' if ok else 'unavailable'
            if ok:
                groups['alarms'] = _rust('router.office_facts.build_alarm_facts', {
                    'alarms': alarms, 'fallback': watchdog['conversationId'] if watchdog else '',
                })['facts']

    def _questions_and_boards(self, state: _Owner, touched: list[dict], groups: dict) -> tuple[bool, bool]:
        decisions_ok = boards_ok = True
        for lead in touched:
            lead_id = lead['conversationId']
            ok, questions = self._read(state.owner, 'owner questions', self._ports.questions, lead)
            decisions_ok &= ok
            if ok:
                facts = [_question_fact(lead, question) for question in questions]
                groups['question:' + lead_id] = {fact['key']: fact for fact in facts}
            ok, revision = self._read(state.owner, 'task board', self._ports.board, lead)
            boards_ok &= ok
            if ok:
                fact = _board_fact(lead, revision) if revision is not None else None
                groups['board:' + lead_id] = {fact['key']: fact} if fact else {}
        return decisions_ok, boards_ok

    def _report_heads(self, state: _Owner, touched: list[dict], leads: list[dict], baseline: bool,
                      groups: dict) -> bool:
        owner, complete = state.owner, True
        for lead in touched:
            ok, pointer = self._read(owner, 'report head', self._ports.report, lead)
            complete &= ok
            if ok:
                fact = _report_fact(lead, pointer) if pointer else None
                groups['report:' + lead['conversationId']] = {fact['key']: fact} if fact else {}
        for lead in leads:
            ok, answer = self._read(owner, 'mailbox', self._ports.report_messages, lead,
                                    None if baseline else state.mailbox_versions.get(lead['conversationId']))
            complete &= ok
            if ok and answer[1] is not None:
                state.mailbox_versions[lead['conversationId']] = answer[0]
                facts = [_message_fact(lead, message) for message in answer[1]]
                groups['message:' + lead['conversationId']] = {fact['key']: fact for fact in facts}
        return complete

    def _results(self, state: _Owner, leads: list[dict], touched: list[dict], baseline: bool, catch_up: bool,
                 ended: list[dict], running: frozenset) -> tuple[dict[str, dict], bool, dict[str, dict]]:
        owner, ok_all = state.owner, True
        results = {key: state.facts[key] for key in state.groups.get('results', ())}
        documents = {key: state.facts[key] for key in state.groups.get('documents', ())}
        if baseline or catch_up:
            for lead in leads:
                ok, found = self._read(owner, 'newest results', self._ports.newest_results, lead, running)
                ok_all &= ok
                if not ok:
                    continue
                unreviewed, accepted = found
                if baseline:
                    for key in [k for k, fact in results.items() if fact['coordinatorId'] == lead['conversationId']]:
                        del results[key]
                results.update((fact['key'], fact) for fact in map(_result_fact, unreviewed))
                documents.update((fact['key'], fact) for fact in map(_document_fact, accepted))
        for fact in ended:
            if not fact.get('assignmentId') or not fact.get('coordinatorId'):
                continue
            placement = {name: fact[name] for name in _RESULT_PLACEMENT}
            ok, found = self._read(owner, 'ended attempt', self._ports.result, placement)
            ok_all &= ok
            if ok and found is not None:
                result = _result_fact(found)
                results[result['key']] = result
        lead_ids = {lead['conversationId'] for lead in touched}
        for key, fact in list(results.items()):
            if fact['coordinatorId'] in lead_ids and not baseline:
                ok, review = self._read(owner, 'review', self._ports.review, fact)
                ok_all &= ok
                if ok and review is not None:
                    del results[key]
                    if review['decision'] == 'accept':
                        document = _document_fact({**fact, 'revision': review['resultRevision']})
                        documents[document['key']] = document
        return results, ok_all, documents

    def _commit(self, state: _Owner, groups: dict[str, dict[str, dict]], coverage: dict[str, str]) -> None:
        from lib.agent_core.events import build_push_frame
        with self._lock:
            if self._closed or self._owners.get(state.owner) is not state:
                return
            diff = _rust('router.office_facts.commit_diff', {
                'facts': state.facts,
                'groups_index': {k: sorted(v) for k, v in state.groups.items()},
                'groups': groups,
            })
            state.facts = diff['facts']
            state.groups = {k: frozenset(v) for k, v in diff['groups_index'].items()}
            state.coverage.update(coverage)
            if not state.built:
                state.built = True
                return
            for status, fact in diff['changes']:
                state.seq += 1
                frame = build_push_frame('office.fact', userId=state.owner, streamId=state.stream_id,
                                         seq=state.seq, state=status, **fact)
                self._stats['frames'] += 1
                self._stats['frameBytes'] += len(json.dumps(frame, ensure_ascii=False, separators=(',', ':')))
                try:
                    self._ports.publish(state.owner, frame)
                except Exception:
                    logger.warning('[OfficeFacts] frame publish failed for owner %s',
                                   state.owner, exc_info=True)


_feed: OfficeFacts | None = None
_feed_lock = threading.Lock()


def _instance() -> OfficeFacts:
    global _feed
    with _feed_lock:
        if _feed is None:
            from lib.agent_core.push import hub
            from lib.conversation_sync.broker import broker
            _feed = OfficeFacts()
            broker.add_scope_listener(_feed.observe_scopes)
            hub.add_listener(_feed.observe_publication)
        return _feed


def snapshot(owner: int) -> dict:
    return _instance().snapshot(owner)


def stats() -> dict | None:
    with _feed_lock:
        feed = _feed
    return feed.stats() if feed is not None else None


def stop() -> None:
    global _feed
    with _feed_lock:
        feed, _feed = _feed, None
    if feed is not None:
        from lib.agent_core.push import hub
        from lib.conversation_sync.broker import broker
        broker.remove_scope_listener(feed.observe_scopes)
        hub.remove_listener(feed.observe_publication)
        feed.close()


__all__ = ['CHANNEL', 'CONTRACT', 'SOURCES', 'TASK', 'OfficeFacts', 'OfficeFactsClosed',
           'StoragePorts', 'snapshot', 'stats', 'stop']
