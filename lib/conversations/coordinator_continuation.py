"""What a Coordinator continuation acts on, read when its Turn is born.

A result, commitment or decision wake (``lib.project_dispatch.continuation``)
authorizes a short, stable brief. The state it acts on is read here, at birth,
and appended to that input: the open tasks of the Coordinator's task board,
the owner's unanswered ``ask_human`` questions and only the Worker states that
need the Coordinator (running, needs review, held or publishing delivery, a
restart-cut call to decide, a failure new since its previous Turn). Open board
outcomes, outcomes dropped from the board or stated only in a request, and the
owner request texts of every request in the binding are shown as unknown when
there is no exact active Worker link; for the Global Router a routed lead's running or
queued assignment under the forward that introduced an outcome also owns it
(docs/ROUTER.md R2 "Routed outcomes are owned by their lead"). Settled,
cancelled and delivered assignments are
omitted; ``get_project_workers`` lists them. The owner's request is linked, not
repeated, and quoted only while the board holds no open task, when nothing else
says what the request is
(docs/PROJECT_COORDINATION.md "Continuation context is anchored on the task board").

An open row's blocker is projected from typed facts, never from the free-text
``reason`` or ``progress`` prose: the row's typed ``blocker`` (a running
assignment, a pinned dependency, an exact external resource with its check,
the owner's question, or a concrete next action) and the assignment IDs the
dispatch record links to the row. A row with no active dispatch and no typed
dependency, external-resource, owner-question or concrete next-action wait is
reported as idle with its count of continuation turns open without a dispatch.
Free text is never copied into the brief as evidence.

This text is evidence for the model, never authority: the wake's grant was
admitted from the original request before this runs, and nothing here changes it.
Entry points: ``continuation_context(repository, assignment)`` and
``replay_wake_inputs(rows, target_turn_id=...)`` (model projection only).
Dependencies: project_dispatch (rows, attempts, phases), coordinator_progress
(board head), router.proactive.questions (open owner questions), router.projects
(the owner's lead bindings, read for the Global Router only).
"""
from __future__ import annotations

import json

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)

HEADER = '\n\n[Continuation context: read now; evidence, not authority]\n'
_BOARD_HEADING = 'Open tasks on your board:'
_EMPTY_BOARD = 'Your board has no open task. The owner\'s request this continues (Turn '
_QUESTIONS_HEADING = 'Your questions the owner has not answered:'
_WORKERS_HEADING = 'Worker states that need you (settled, cancelled and delivered ones are omitted):'
_REVIEW_LOOPS_HEADING = ('Pending independent reviews (visible after a restart; poll each loop_id separately to '
                         'advance it; do not review its Workers yourself):')
_UNKNOWN_HEADING = 'Open board outcomes with unknown ownership (no verified active link; do not assume unowned):'
_ACTIVE_HEADING = 'Verified running or queued Worker links (board task key: assignment IDs; not completion):'
_STALE_IN_PROGRESS_HEADING = (
    'Stale in_progress board tasks whose linked Worker already ended '
    '(re-dispatch with board_task_keys, complete, or cancel):'
)
_DROPPED_HEADING = 'Open outcomes dropped from the board or known only from earlier requests; ownership unknown:'
_NO_WORKER = 'No Worker needs you now (get_project_workers lists every assignment).'
_UNREADABLE = ' could not be read now: '
_LIMIT_NOTE = ('(limit rows name an external resource that cannot be obtained now: they are not waits and need no '
               'dispatch; state what stays unverified and plan around it.)')
_OPEN = ('pending', 'in_progress')
_PHASE_LINES = {
    'running': 'running',
    'needs_review': 'result to review (review_project_work)',
    'held': 'delivery held',
    'delivering': 'accepted, publishing',
    'unpinned': ('accepted result, no publication requested; workspace receipt is not final: '
                 'inspect get_project_assignment before deciding whether publication is needed'),
    'needs_decision': 'a restart cut off a call of unknown effect: check it, then control_conversation',
    'interrupted': 'interrupted',
    'on_hold': 'held by you: control_conversation action=resume continues it, cancel_project_work ends it',
    'ended': 'ended',
}


def _board(repository, assignment):
    """The open tasks of this binding's board, or None when it is unreadable."""
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.coordinator_task_history import CoordinatorTaskHistory
    scope, _, head = CoordinatorTaskProgress(repository.owner, repository.project, client=repository.client,
        clock=repository.clock, bindings=repository.binding_repository).current()
    if head is None or not _matches_wake(scope, assignment):
        return []
    keys = head.get('taskKeys') or []
    tasks = [dict(task, key=keys[index]) if index < len(keys) and keys.count(keys[index]) == 1 else task
             for index, task in enumerate(head['board']['tasks']) if task['status'] in _OPEN]
    try:
        first_seen = {entry['key']: entry.get('firstSeenAt')
                      for entry in CoordinatorTaskHistory(repository.owner, repository.project,
                          client=repository.client, clock=repository.clock,
                          bindings=repository.binding_repository).tasks(scope['coordinatorId'])}
    except Exception as error:
        logger.warning('[Coordinator] continuation context: task history unreadable: %s',
                       type(error).__name__, exc_info=True)
        first_seen = {}
    for task in tasks:
        task['firstSeenAt'] = first_seen.get(task.get('key'))
    return tasks


def _matches_wake(scope, assignment):
    return (scope is not None and scope['owner'] == assignment['grant']['owner']
            and scope['projectPath'] == assignment['request']['projectPath']
            and scope['coordinatorId'] == assignment['request']['coordinatorId']
            and scope['bindingRevision'] == assignment['grant']['bindingRevision'])


def _questions(repository, coordinator_id):
    from lib.router.proactive.questions import open_questions
    return open_questions(repository.owner, coordinator_id=coordinator_id, client=repository.client)


def _binding_rows(repository, assignment):
    """Every assignment row of this wake's Coordinator binding, newest first."""
    from lib.project_dispatch.history import page
    rows, cursor = [], None
    while True:
        current = page(repository, cursor)
        rows.extend(row for row in current['rows'] if _same_binding(repository, assignment, row))
        cursor = current['olderCursor']
        if cursor is None:
            return rows


def _same_binding(repository, assignment, row):
    request, grant, wake_grant = row['request'], row['grant'], assignment['grant']
    return (request['coordinatorId'] == assignment['request']['coordinatorId']
            and request['projectPath'] == repository.project
            and grant['owner'] == repository.owner == wake_grant['owner']
            and grant.get('bindingRevision') == wake_grant['bindingRevision']
            and grant['tenant'] == wake_grant['tenant'])


def _awaits_lead(row):
    """An unreviewed result, or an accept that pinned no checkpoint, read from the row alone."""
    review = row.get('review')
    return (row['request'].get('profile', {}).get('mode') != 'coordinator'
            and not row['grant']['revoked'] and row.get('execution') is not None
            and (review is None or (review.get('decision') == 'accept' and not row.get('publication'))))


def _workers(repository, assignment, binding_rows=None):
    """``(assignment_id, phase, title)`` of the Worker states that need the Coordinator.

    The wake's own request lists every actionable state. A Worker of an earlier
    request of the same binding is listed while only this lead can move it: its
    result was never reviewed, or was accepted without a checkpoint to publish.
    Nothing else wakes the lead for those once their request has finished.
    """
    from lib.project_dispatch.continuation import _group, worker_phase, worker_summaries
    request = assignment['request']
    origin = request['delegation']['attemptId']
    value, _ = repository._load(repository._selection(sources=[origin]))
    rows = _group(value, origin)
    own = {row['id'] for row in rows}
    earlier = [row for row in (binding_rows if binding_rows is not None
                               else _binding_rows(repository, assignment))
               if row['id'] not in own and _awaits_lead(row)]
    pinned = {row['id']: bool(row.get('publication')) for row in rows + earlier}
    loop_handles = {row['id']: row['request']['reviewLoopId'] for row in rows + earlier
                    if row['request'].get('reviewLoopId') and _same_binding(repository, assignment, row)}
    summaries = worker_summaries(repository, rows)
    summaries += [summary for summary in worker_summaries(repository, earlier)
                  if worker_phase(summary) in ('needs_review', 'held', 'delivering')]
    previous = repository.get_attempt((request.get('coordinatorWake') or {}).get('previousAttemptId') or origin)
    since = (previous or {}).get('createdAt', 0)
    found = []
    for summary in summaries:
        phase = worker_phase(summary)
        if phase in ('settled', 'cancelled'):
            continue
        if phase in ('ended', 'interrupted'):
            attempt = repository.get_attempt(summary['attempt_id']) or {}
            if phase == 'interrupted':
                from lib.conversations.restart_resume import unknown_effects_to_review
                turn = repository.turn_get(summary['conversation_id'], attempt.get('turnId'),
                                           user_id=repository.owner) or {}
                if unknown_effects_to_review(turn):
                    phase = 'needs_decision'
            if phase != 'needs_decision' and (attempt.get('settledAt') or 0) < since:
                continue  # Its previous Turn already had this result to judge.
        if phase in ('held', 'delivering') and not pinned[summary['assignment_id']]:
            phase = 'unpinned'
        title = summary['title'].split('\n', 1)[0]
        if summary['assignment_id'] in loop_handles:
            title += ' (review loop ' + loop_handles[summary['assignment_id']] + '; poll separately)'
        found.append((summary['assignment_id'], phase, title))
    return found


def _outcome_ownership(tasks, active, dropped, routed):
    """Only committed board/history identities can join ordinary live assignments."""
    return _rb.invoke('continuation', 'outcome_ownership',
        tasks=list(tasks), active=dict(active), dropped=list(dropped), routed=list(routed),
    )


def _task_links(repository, rows, *, tracked_ids=None):
    """``(active, dispatched, active_ids, assignment_ids, phases, revisions, ended_at)`` of this binding's Workers.

    ``active`` keeps the existing running/queued ownership meaning. ``dispatched``
    is the computed fact the brief reports: an assignment existed for the row,
    whatever its phase now is. ``active_ids`` and ``assignment_ids`` let the
    brief verify a typed ``active_dispatch`` without trusting the row's prose;
    ``phases`` and ``revisions`` verify a ``blocked_by_dependency`` or dead
    ``active_dispatch`` against the live assignment instead of its claim;
    ``ended_at`` records settlement timestamps (ms) for ended board-linked
    assignments so continuation turn counts reflect idleness since the Worker
    stopped rather than claiming 0 turns forever.
    """
    from lib.project_dispatch.continuation import ACTIVE_ASSIGNMENT_STATUSES, worker_phase, worker_summaries

    tracked = set(tracked_ids or ())
    active, dispatched, active_ids, assignment_ids, phases, revisions, ended_at = (
        {}, {}, set(), set(), {}, {}, {})
    for row, summary in zip(rows, worker_summaries(repository, rows)):
        assignment_ids.add(row['id'])
        phases[row['id']] = worker_phase(summary)
        revisions[row['id']] = row['grant'].get('revision')
        keys = row['request'].get('boardTaskKeys') or ()
        if summary['status'] in ACTIVE_ASSIGNMENT_STATUSES:
            active_ids.add(row['id'])
        elif keys or row['id'] in tracked:
            stamp = None
            if summary.get('attempt_id'):
                attempt = repository.get_attempt(summary['attempt_id'])
                if isinstance(attempt, dict):
                    stamp = attempt.get('settledAt') or attempt.get('updatedAt') or attempt.get('createdAt')
            if stamp is None:
                created = row['grant'].get('createdAt')
                if isinstance(created, (int, float)) and not isinstance(created, bool) and created > 0:
                    stamp = int(created * 1000)
            if isinstance(stamp, (int, float)) and not isinstance(stamp, bool) and stamp > 0:
                ended_at[row['id']] = int(stamp)
        for key in keys:
            dispatched.setdefault(key, []).append((row['id'], phases[row['id']]))
            if summary['status'] in ACTIVE_ASSIGNMENT_STATUSES:
                active.setdefault(key, []).append(row['id'])
    return active, dispatched, active_ids, assignment_ids, phases, revisions, ended_at


def _lead_live_sources(owner, tenant, client):
    """``(lead conversation, authorization source)`` of every running/queued lead assignment.

    Every project lead of the owner, over its whole dispatch history for its
    current binding; the router home and the Watchdog are not leads.
    """
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.project_dispatch.continuation import worker_summaries
    from lib.project_dispatch.history import page
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.router.home import is_router_home
    from lib.router.projects import binding_page
    from lib.router.watchdog.binding import is_watchdog_location
    cursor = None
    while True:
        _bindings, paths, cursor = binding_page(owner, cursor, client)
        for project in paths:
            if is_router_home(owner, project) or is_watchdog_location(owner, project):
                continue
            binding = ProjectCoordinationRepository(owner, client=client).read(project)
            if binding['availability'] != 'available':
                continue
            lead = ProjectDispatchRepository(owner, project, client=client)
            rows, older = [], None
            while True:
                current = page(lead, older)
                rows.extend(row for row in current['rows']
                            if row['request'].get('coordinatorId') == binding['conversationId']
                            and row['request'].get('projectPath') == lead.project
                            and row['grant'].get('owner') == owner and row['grant'].get('tenant') == tenant
                            and row['grant'].get('bindingRevision') == binding['revision']
                            and row['request'].get('profile', {}).get('mode') != 'coordinator')
                older = current['olderCursor']
                if older is None:
                    break
            for row, summary in zip(rows, worker_summaries(lead, rows)):
                if summary['status'] in ('queued', 'pending', 'running'):
                    yield binding['conversationId'], row['request']['authorizationSource']
        if cursor is None:
            return


def _source_identity(source):
    """Authored message identity, not just the carrier Turn."""
    res = _rb.call('continuation', {'action': 'source_identity', 'source': source})
    return tuple(res) if res is not None else None


def _routed_request_sources(repository, router_id, tenant):
    """Exact router source messages forwarded to a lead with active work."""
    from lib.router.home import is_router_home
    if not is_router_home(repository.owner, repository.project):
        return set()
    from lib.turn_initiation import steered_input_turn
    sources = set()
    for lead_id, source in _lead_live_sources(repository.owner, tenant, repository.client):
        if source['conversationId'] != lead_id or 'guidanceId' in source or 'ownerDelegation' in source:
            continue
        turn = repository.turn_get(lead_id, source['turnId'], user_id=repository.owner)
        if 'steerId' in source:
            try:
                turn = steered_input_turn(turn, source['steerId'])
            except ValueError:
                continue
        origin = ((turn or {}).get('projection') or {}).get('origin')
        forwarded = origin.get('forwardedFrom') if isinstance(origin, dict) else None
        if isinstance(forwarded, dict) and forwarded.get('conversationId') == router_id:
            identity = _source_identity(forwarded)
            if identity is not None:
                sources.add(identity)
    return sources


def _routed_keys(sources, outcomes):
    """Only a matching authored source message proves coverage, never timing."""
    return {outcome['key'] for outcome in outcomes if outcome.get('sourceIdentity') in sources}


def _history_pages(history, group):
    """Every task of one group of the current binding's durable board history."""
    tasks = []
    cursor = None
    while True:
        current = history.read(group=group, cursor=cursor)
        tasks.extend(current['tasks'])
        cursor = current['nextCursor']
        if cursor is None:
            return tasks


def _history_keys(task):
    from lib.conversations.coordinator_task_history import title_key
    return {task['key'], title_key(task['title']), *(title_key(title) for title in task.get('formerTitles') or ())}


def _ownership(repository, assignment, tasks, binding_rows):
    """Exact active links and unknown outcomes across the current binding.

    Current tasks and durable history can carry an observed key. Transcript and
    request-only outcomes remain visible but never supply an ordinary link.
    """
    from lib.conversations.coordinator_task_history import CoordinatorTaskHistory, fold_boards
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    progress = CoordinatorTaskProgress(repository.owner, repository.project, client=repository.client,
                                       clock=repository.clock, bindings=repository.binding_repository)
    scope, _, head = progress.current()
    if not _matches_wake(scope, assignment):
        return None
    current_keys = set((head or {}).get('taskKeys') or ())
    rows = []
    requests = []
    for row in binding_rows:
        if row['request'].get('profile', {}).get('mode') == 'coordinator':
            requests.append(row)
        else:
            rows.append(row)
    tracked_ids = {
        task['blocker']['assignmentId'] for task in tasks
        if isinstance(task.get('blocker'), dict)
        and task['blocker'].get('kind') == 'active_dispatch'
        and isinstance(task['blocker'].get('assignmentId'), str)
    }
    active, dispatched, active_ids, assignment_ids, phases, revisions, ended_at = _task_links(
        repository, rows, tracked_ids=tracked_ids)
    history = CoordinatorTaskHistory(repository.owner, repository.project, client=repository.client,
                                     clock=repository.clock, bindings=repository.binding_repository)
    page = history.read(group='dropped')
    recorded = page.get('recorded', True)
    dropped = [task for task in page['tasks'] if task['key'] not in current_keys]
    cursor = page['nextCursor']
    while cursor is not None:
        current = history.read(group='dropped', cursor=cursor)
        dropped.extend(task for task in current['tasks'] if task['key'] not in current_keys)
        cursor = current['nextCursor']
    if not recorded and scope is not None:
        # A head written before task history keeps every earlier board in the
        # transcript; fold those revisions here without writing anything.
        from lib.conversations.coordinator_task_history import transcript_boards
        boards = [board for board in transcript_boards(scope)
                  if board['revision'] <= (head or {}).get('board', {}).get('revision', 0)]
        records, _ = fold_boards(scope, boards)
        for key, record in records.items():
            if key in current_keys:
                continue
            if record['status'] in _OPEN and record.get('departedAt'):
                dropped.append({'key': key, 'title': record['title'], 'status': record['status'],
                                'historicalOnly': True})
    recorded_keys = set()
    if recorded and scope is not None:
        for group in ('in_progress', 'pending', 'completed', 'cancelled'):
            recorded_keys.update(key for task in _history_pages(history, group) for key in _history_keys(task))
    stated = _stated_outcomes(repository, requests, recorded_keys)
    merged = {task['key']: task for task in dropped}
    for task in stated:
        merged.setdefault(task['key'], dict(task, historicalOnly=True))
    sources = _routed_request_sources(repository, assignment['request']['coordinatorId'],
                                    assignment['grant']['tenant'])
    routed = _routed_keys(sources, merged.values())
    if not _matches_wake(progress._scope()[0], assignment):
        return None  # Rebinding during the history walk invalidates its evidence.
    ownership = _outcome_ownership(tasks, active, list(merged.values()), routed)
    ownership['dispatched'] = dispatched
    ownership['activeIds'] = active_ids
    ownership['assignmentIds'] = assignment_ids
    ownership['phases'] = phases
    ownership['revisions'] = revisions
    ownership['endedAt'] = ended_at
    return ownership


def _stated_outcomes(repository, requests, recorded_keys):
    """Outcomes a request's durable Turn states that the current board no longer shows.

    Its own board revisions, read through the task history's parser and folded
    with its identity rule, supply the dropped tasks the current head has never
    recorded. Its owner request text is added when that Turn states no outcome
    at all and the request has no durable finish receipt; a request the lead
    finished, or whose work the current board/history already states, adds none.
    """
    from lib.conversations.coordinator_task_history import (
        boards_from_rounds, fold_boards, title_key)
    value, _ = repository._load()
    settlements = {receipt['sourceAttemptId'] for receipt in value.get('coordinatorSettlements', [])}
    outcomes = {}
    for row in requests:
        # An unborn request (this wake's own row at its birth, or a deferred
        # wake) has no Turn yet; storage refuses a Turn read without an id.
        if row.get('execution') is None:
            continue
        turn = repository.turn_get(row['request']['recipientId'], row['execution']['turnId'],
                                   user_id=repository.owner)
        if not isinstance(turn, dict):
            continue
        origin = row['request']['delegation']['attemptId']
        scope = {'owner': repository.owner, 'projectPath': repository.project,
                 'coordinatorId': row['request']['coordinatorId'],
                 'bindingRevision': row['grant']['bindingRevision']}
        boards = boards_from_rounds(list(turn.get('toolRounds') or ()))
        records, _ = fold_boards(scope, boards)
        for key, record in records.items():
            if record['status'] not in _OPEN or not record.get('departedAt'):
                continue
            if key in recorded_keys or title_key(record['title']) in recorded_keys:
                continue
            outcomes.setdefault(key, {'key': key, 'title': record['title'], 'status': record['status']})
        if not boards and origin not in settlements:
            source = row['request']['authorizationSource']
            identity = _source_identity(source)
            text = _source_request(repository, source)
            if text:
                outcomes.setdefault(('request', origin, identity),
                                    {'key': 'request:' + row['id'], 'title': text, 'status': 'in_progress',
                                     'sourceIdentity': identity})
    return list(outcomes.values())


def _source_request(repository, source):
    """The owner's words of the request this wake serves."""
    if 'ownerDelegation' in source:
        return ''  # A lead acted on its own judgment: no owner words to quote.
    turn = repository.turn_get(source['conversationId'], source['turnId'], user_id=repository.owner)
    if 'guidanceId' in source:
        from lib.project_dispatch.delegation import answered_question
        answered = answered_question((turn or {}).get('projection'), source['guidanceId'])
        turn = {'projection': {'content': answered['guidanceResponse'] if answered else ''}}
    elif 'steerId' in source:
        from lib.turn_initiation import steered_input_turn
        turn = steered_input_turn(turn, source['steerId'])
    content = ((turn or {}).get('projection') or {}).get('content') or ''
    if not isinstance(content, str):
        content = json.dumps(content, ensure_ascii=False)
    from lib.project_dispatch.repository import CONTRACT
    limit = CONTRACT['delegationDefaults']['sourceExcerptChars']
    return content[:limit] + (' [excerpt; get_conversation has the rest]' if len(content) > limit else '')


def _read(what, read, lines):
    """One section's read; a failure is stated in the input instead of failing the wake's birth."""
    try:
        return read()
    except Exception as error:
        logger.warning('[Coordinator] continuation context: %s unreadable: %s', what, type(error).__name__,
                       exc_info=True)
        lines.append('(' + what + _UNREADABLE + type(error).__name__ + '; read it yourself before '
                     'relying on it.)')
        return None


def _blocker_wait(blocker):
    """The typed wait in the human's terms, or None when the blocker is not complete."""
    return _rb.call('continuation', {'action': 'blocker_wait', 'blocker': blocker})


def _task_is_limit(task):
    """Whether the row states a terminal limit: its external resource cannot be obtained now."""
    return bool(_rb.call('continuation', {'action': 'task_is_limit', 'task': task}))


def _generic_action(action):
    return bool(_rb.call('continuation', {'action': 'generic_action', 'text': action}))


def _row_is_idle(task, links, active_ids, assignment_ids=None, phases=None, revisions=None):
    """Nothing acts on this row now and no typed claim names a real wait."""
    return bool(_rb.invoke('continuation', 'row_is_idle',
        task=task, links=[[aid, ph] for aid, ph in (links or ())], active_ids=list(active_ids or ()),
        assignment_ids=list(assignment_ids) if assignment_ids is not None else None,
        phases=dict(phases) if phases is not None else None,
        revisions=dict(revisions) if revisions is not None else None,
    ))


def _continuation_wake_times(repository, binding_rows):
    """Creation times of the continuation wakes already dispatched in this binding."""
    times = []
    for row in binding_rows:
        if not row['request'].get('coordinatorWake'):
            continue
        attempt_id = (row.get('execution') or {}).get('attemptId')
        attempt = repository.get_attempt(attempt_id) if attempt_id else None
        if attempt and attempt.get('createdAt'):
            times.append(int(attempt['createdAt']))
    return times


def _stale_in_progress_lines(tasks, ownership, wake_times):
    """Positive-fact list of ``in_progress`` rows whose linked Worker already ended."""
    dispatched = ownership.get('dispatched') if ownership else None
    if dispatched is None or not tasks:
        return []
    return _rb.invoke('continuation', 'stale_in_progress_lines',
        tasks=list(tasks), active=dict(ownership.get('active') or {}),
        dispatched={k: [[aid, ph] for aid, ph in v] for k, v in dispatched.items()},
        active_ids=list(ownership.get('activeIds') or ()),
        assignment_ids=list(ownership['assignmentIds'])
                           if ownership.get('assignmentIds') is not None else None,
        phases=dict(ownership.get('phases') or {}),
        wake_times=list(wake_times) if wake_times is not None else None,
        ended_at=dict(ownership.get('endedAt') or {}),
    )


def _board_task_line(task, dispatched, assignment_ids, active_ids, wake_times, phases=None, revisions=None,
                     ended_at=None):
    """One open row: its typed blocker or idle instruction, and computed dispatch facts."""
    return _rb.invoke('continuation', 'board_task_line',
        task=task,
        dispatched={k: [[aid, ph] for aid, ph in v] for k, v in dispatched.items()}
                       if dispatched is not None else None,
        assignment_ids=list(assignment_ids) if assignment_ids is not None else None,
        active_ids=list(active_ids) if active_ids is not None else None,
        wake_times=list(wake_times) if wake_times is not None else None,
        phases=dict(phases) if phases is not None else None,
        revisions=dict(revisions) if revisions is not None else None,
        ended_at=dict(ended_at) if ended_at is not None else None,
    )


def _task_key_suffix(task):
    return ' (task key ' + task['key'] + ')' if task.get('key') and not task.get('historicalOnly') else ''


def continuation_context(repository, assignment) -> str:
    """The appended context of one Coordinator wake input (``HEADER`` and its sections)."""
    request = assignment['request']
    lines = []
    tasks = _read('Your task board', lambda: _board(repository, assignment), lines)
    binding_rows = _read('Your assignments', lambda: _binding_rows(repository, assignment), lines)
    ownership = (_read('Outcome ownership',
                       lambda: _ownership(repository, assignment, tasks, binding_rows), lines)
                 if tasks is not None and binding_rows is not None else None)
    wake_times = None
    if tasks:
        try:
            wake_times = (_continuation_wake_times(repository, binding_rows)
                          if binding_rows is not None else None)
        except Exception as error:
            logger.warning('[Coordinator] continuation context: continuation turns unreadable: %s',
                           type(error).__name__, exc_info=True)
            wake_times = None
        dispatched = ownership.get('dispatched') if ownership is not None else None
        active_ids = ownership.get('activeIds') if ownership is not None else None
        assignment_ids = ownership.get('assignmentIds') if ownership is not None else None
        phases = ownership.get('phases') if ownership is not None else None
        revisions = ownership.get('revisions') if ownership is not None else None
        ended_at = ownership.get('endedAt') if ownership is not None else None
        lines.append(_BOARD_HEADING)
        limit = False
        for task in tasks:
            lines.append(_board_task_line(task, dispatched, assignment_ids, active_ids, wake_times,
                                          phases, revisions, ended_at))
            limit = limit or _task_is_limit(task)
        if limit:
            lines.append(_LIMIT_NOTE)
    elif tasks is not None:
        source = request['authorizationSource']
        lines.append(_EMPTY_BOARD + source['turnId'] + '):')
        excerpt = _read('The owner\'s request', lambda: _source_request(repository, source), lines)
        if excerpt is not None:
            lines.append(excerpt)
    questions = _read('Your open owner questions', lambda: _questions(repository, request['coordinatorId']),
                      lines)
    if questions:
        lines.append(_QUESTIONS_HEADING)
        for question in questions:
            line = '- ' + str(question.get('question') or '').strip()
            if question.get('default'):
                line += ' (your default meanwhile: ' + str(question['default']) + ')'
            lines.append(line + ' [Turn ' + str(question.get('turnId')) + ']')
    if ownership:
        if ownership['active']:
            lines.append(_ACTIVE_HEADING)
            lines.extend(f"- [active_owner] {key}: {', '.join(ids)}" for key, ids in ownership['active'].items())
        stale_in_progress = _stale_in_progress_lines(tasks, ownership, wake_times)
        if stale_in_progress:
            lines.append(_STALE_IN_PROGRESS_HEADING)
            lines.extend(stale_in_progress)
        if ownership['unknown']:
            lines.append(_UNKNOWN_HEADING)
            lines.extend('- [ownership_unknown] ' + task['title'] + _task_key_suffix(task)
                         for task in ownership['unknown'])
        if ownership['dropped']:
            lines.append(_DROPPED_HEADING)
            lines.extend('- [dropped] ' + task['title'] + _task_key_suffix(task) for task in ownership['dropped'])
    workers = _read('Worker states', lambda: _workers(repository, assignment, binding_rows), lines)
    loops = _read('Pending independent reviews', lambda: _pending_review_loops(repository, assignment), lines)
    if loops:
        known = {identity for identity, _phase, _title in workers} if workers is not None else None
        lines.append(_REVIEW_LOOPS_HEADING)
        lines.extend(_review_loop_line(loop, known) for loop in loops)
    if workers:
        lines.append(_WORKERS_HEADING)
        lines.extend('- ' + identity + ': ' + _PHASE_LINES[phase] + ' — ' + title
                     for identity, phase, title in workers)
    elif workers is not None:
        lines.append(_NO_WORKER)
    return HEADER + '\n'.join(lines)


def _pending_review_loops(repository, assignment):
    """Read this binding's unfinished loops from their own durable records."""
    from . import review_loops
    request, grant = assignment['request'], assignment['grant']
    return review_loops.pending_for_scope({
        'user_id': repository.owner, 'project_path': repository.project,
        'conversation_id': request['coordinatorId'],
        'binding_revision': grant.get('bindingRevision'), 'tenant_id': grant.get('tenant')})


def _review_loop_line(loop, known):
    """One pending loop: its handle, phase and current Workers, never its authority."""
    return _rb.invoke('continuation', 'review_loop_line',
        loop_obj=loop, known_workers=list(known) if known is not None else None,
    )


def continuation_context_subject(text: str) -> str | None:
    """What a wake's appended context is about, or None when ``text`` has none."""
    return _rb.invoke('continuation', 'continuation_context_subject', text=text)


def _undispatched_wake_reply(turn):
    """Require a first-round local refusal and no output, tools, or owner steer."""
    return bool(_rb.invoke('continuation', 'undispatched_wake_reply', turn=turn))


def _plain_wake_input(turn):
    """Return the exact generated brief/source, shared snapshot, and Worker section."""
    if (turn.get('kind') != 'input' or turn.get('actor') != 'virtual_user' or turn.get('status') != 'completed'
            or (turn.get('settlement') or {}).get('cause') != 'orchestration_generated'):
        return None
    from lib.turn_initiation import INITIATOR_BRAIN, resolve_turn_initiator
    if resolve_turn_initiator(turn) != INITIATOR_BRAIN:
        return None
    projection = turn.get('projection') or {}
    content = projection.get('content')
    if not isinstance(content, str) or HEADER not in content or any(projection.get(key) for key in (
            'attachments', 'images', 'videos', 'pdfTexts', 'replyQuote', 'replyQuotes',
            'convRefTexts', 'planExecution', 'usageRecovery')):
        return None
    parts = _rb.call('continuation', {'action': 'split_wake_content', 'content': content})
    if parts is None:
        return None
    from lib.project_dispatch.continuation import CONTINUATION_BRIEF_MARK
    from lib.project_dispatch.delegation import WORKER_INPUT_SOURCE_TAIL, worker_input_brief
    brief = parts[0]
    if (CONTINUATION_BRIEF_MARK not in brief or not brief.endswith(WORKER_INPUT_SOURCE_TAIL)
            or worker_input_brief(brief) is None):
        return None
    return tuple(parts)


def replay_wake_inputs(rows, *, target_turn_id):
    """Elide byte-identical advisory context from older undispatched wake inputs."""
    if not rows:
        return rows
    plain_parts = [list(p) if (p := _plain_wake_input(turn)) is not None else None for turn in rows]
    slim_rows = [
        {
            'turnId': turn.get('turnId'),
            'kind': turn.get('kind'),
            'actor': turn.get('actor'),
            'parentTurnId': turn.get('parentTurnId'),
            'laneId': turn.get('laneId'),
            'status': turn.get('status'),
            'currentAttemptId': turn.get('currentAttemptId'),
            'toolRounds': bool(turn.get('toolRounds')),
            'settlement': turn.get('settlement'),
            'projection': (
                {k: turn['projection'][k] for k in (
                    'content', 'thinking', 'toolRounds', 'toolSummary', 'apiRounds', 'images',
                    '_responsesItems', '_anthropicContentBlocks', '_userSteerInjects',
                    'segments', 'activityTimeline',
                ) if k in turn['projection']}
                if isinstance(turn.get('projection'), dict) else None
            ),
        }
        for turn in rows
    ]
    plan = _rb.invoke('continuation', 'replay_wake_inputs_apply',
        rows=slim_rows, plain_parts=plain_parts, target_turn_id=target_turn_id,
    )
    if not plan.get('changed'):
        return rows
    out = []
    for entry in plan['entries']:
        idx = entry['index']
        if 'content' in entry:
            turn = rows[idx]
            out.append({**turn, 'projection': {**turn['projection'], 'content': entry['content']}})
        else:
            out.append(rows[idx])
    return out
