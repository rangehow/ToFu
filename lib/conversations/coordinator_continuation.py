"""What a Coordinator continuation acts on, read when its Turn is born."""
from __future__ import annotations

import json

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
HEADER = '\n\n[Continuation context: read now; evidence, not authority]\n'
_BOARD_HEADING = 'Open tasks on your board:'
_EMPTY_BOARD = "Your board has no open task. The owner's request this continues (Turn "
_QUESTIONS_HEADING = 'Your questions the owner has not answered:'
_WORKERS_HEADING = 'Worker states that need you (settled, cancelled and delivered ones are omitted):'
_REVIEW_LOOPS_HEADING = ('Pending independent reviews (visible after a restart; poll each loop_id separately to '
                         'advance it; do not review its Workers yourself):')
_UNKNOWN_HEADING = 'Open board outcomes with unknown ownership (no verified active link; do not assume unowned):'
_ACTIVE_HEADING = 'Verified running or queued Worker links (board task key: assignment IDs; not completion):'
_STALE_IN_PROGRESS_HEADING = ('Stale in_progress board tasks whose linked Worker already ended '
                              '(re-dispatch with board_task_keys, complete, or cancel):')
_DROPPED_HEADING = 'Open outcomes dropped from the board or known only from earlier requests; ownership unknown:'
_NO_WORKER = 'No Worker needs you now (get_project_workers lists every assignment).'
_UNREADABLE = ' could not be read now: '
_LIMIT_NOTE = ('(limit rows name an external resource that cannot be obtained now: they are not waits and need no '
               'dispatch; state what stays unverified and plan around it.)')
_OPEN = ('pending', 'in_progress')
_PHASE_LINES = {
    'running': 'running', 'needs_review': 'result to review (review_project_work)',
    'held': 'delivery held', 'delivering': 'accepted, publishing',
    'unpinned': ('accepted result, no publication requested; workspace receipt is not final: '
                 'inspect get_project_assignment before deciding whether publication is needed'),
    'needs_decision': 'a restart cut off a call of unknown effect: check it, then control_conversation',
    'interrupted': 'interrupted',
    'on_hold': 'held by you: control_conversation action=resume continues it, cancel_project_work ends it',
    'ended': 'ended',
}


def _board(repository, assignment):
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.coordinator_task_history import CoordinatorTaskHistory
    scope, _, head = CoordinatorTaskProgress(repository.owner, repository.project, client=repository.client,
        clock=repository.clock, bindings=repository.binding_repository).current()
    if head is None or not _matches_wake(scope, assignment):
        return []
    keys = head.get('taskKeys') or []
    tasks = [dict(t, key=keys[i]) if i < len(keys) and keys.count(keys[i]) == 1 else dict(t)
             for i, t in enumerate(head['board']['tasks']) if t['status'] in _OPEN]
    try:
        first_seen = {e['key']: e.get('firstSeenAt') for e in CoordinatorTaskHistory(
            repository.owner, repository.project, client=repository.client, clock=repository.clock,
            bindings=repository.binding_repository).tasks(scope['coordinatorId'])}
    except Exception as error:
        logger.warning('[Coordinator] continuation context: task history unreadable: %s', type(error).__name__, exc_info=True)
        first_seen = {}
    for t in tasks:
        t['firstSeenAt'] = first_seen.get(t.get('key'))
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
    from lib.project_dispatch.history import page
    rows, cursor = [], None
    while True:
        cur = page(repository, cursor)
        rows.extend(r for r in cur['rows'] if _same_binding(repository, assignment, r))
        cursor = cur['olderCursor']
        if cursor is None:
            return rows


def _same_binding(repository, assignment, row):
    req, grant, wg = row['request'], row['grant'], assignment['grant']
    return (req['coordinatorId'] == assignment['request']['coordinatorId'] and req['projectPath'] == repository.project
            and grant['owner'] == repository.owner == wg['owner']
            and grant.get('bindingRevision') == wg['bindingRevision'] and grant['tenant'] == wg['tenant'])


def _awaits_lead(row):
    review = row.get('review')
    return (row['request'].get('profile', {}).get('mode') != 'coordinator'
            and not row['grant']['revoked'] and row.get('execution') is not None
            and (review is None or (review.get('decision') == 'accept' and not row.get('publication'))))


def _workers(repository, assignment, binding_rows=None):
    from lib.project_dispatch.continuation import _group, worker_phase, worker_summaries
    req = assignment['request']
    origin = req['delegation']['attemptId']
    value, _ = repository._load(repository._selection(sources=[origin]))
    rows = _group(value, origin)
    own = {r['id'] for r in rows}
    earlier = [r for r in (binding_rows if binding_rows is not None else _binding_rows(repository, assignment))
               if r['id'] not in own and _awaits_lead(r)]
    pinned = {r['id']: bool(r.get('publication')) for r in rows + earlier}
    loop_handles = {r['id']: r['request']['reviewLoopId'] for r in rows + earlier
                    if r['request'].get('reviewLoopId') and _same_binding(repository, assignment, r)}
    summaries = worker_summaries(repository, rows) + [
        s for s in worker_summaries(repository, earlier) if worker_phase(s) in ('needs_review', 'held', 'delivering')]
    prev = repository.get_attempt((req.get('coordinatorWake') or {}).get('previousAttemptId') or origin)
    since, found = (prev or {}).get('createdAt', 0), []
    for s in summaries:
        phase = worker_phase(s)
        if phase in ('settled', 'cancelled'):
            continue
        if phase in ('ended', 'interrupted'):
            att = repository.get_attempt(s['attempt_id']) or {}
            if phase == 'interrupted':
                from lib.conversations.restart_resume import unknown_effects_to_review
                if unknown_effects_to_review(repository.turn_get(s['conversation_id'], att.get('turnId'), user_id=repository.owner) or {}):
                    phase = 'needs_decision'
            if phase != 'needs_decision' and (att.get('settledAt') or 0) < since:
                continue
        if phase in ('held', 'delivering') and not pinned[s['assignment_id']]:
            phase = 'unpinned'
        title = s['title'].split('\n', 1)[0]
        if s['assignment_id'] in loop_handles:
            title += ' (review loop ' + loop_handles[s['assignment_id']] + '; poll separately)'
        found.append((s['assignment_id'], phase, title))
    return found


def _outcome_ownership(tasks, active, dropped, routed):
    return _rb.invoke('continuation', 'outcome_ownership',
        tasks=list(tasks), active=dict(active), dropped=list(dropped), routed=list(routed))


def _task_links(repository, rows, *, tracked_ids=None):
    from lib.project_dispatch.continuation import ACTIVE_ASSIGNMENT_STATUSES, worker_phase, worker_summaries
    tracked = set(tracked_ids or ())
    active, dispatched, active_ids, assignment_ids, phases, revisions, ended_at = {}, {}, set(), set(), {}, {}, {}
    for row, summary in zip(rows, worker_summaries(repository, rows)):
        aid = row['id']
        assignment_ids.add(aid)
        phases[aid], revisions[aid] = worker_phase(summary), row['grant'].get('revision')
        keys = row['request'].get('boardTaskKeys') or ()
        if summary['status'] in ACTIVE_ASSIGNMENT_STATUSES:
            active_ids.add(aid)
        elif keys or aid in tracked:
            stamp = None
            if summary.get('attempt_id'):
                att = repository.get_attempt(summary['attempt_id'])
                if isinstance(att, dict):
                    stamp = att.get('settledAt') or att.get('updatedAt') or att.get('createdAt')
            if stamp is None:
                created = row['grant'].get('createdAt')
                if isinstance(created, (int, float)) and not isinstance(created, bool) and created > 0:
                    stamp = int(created * 1000)
            if isinstance(stamp, (int, float)) and not isinstance(stamp, bool) and stamp > 0:
                ended_at[aid] = int(stamp)
        for key in keys:
            dispatched.setdefault(key, []).append((aid, phases[aid]))
            if summary['status'] in ACTIVE_ASSIGNMENT_STATUSES:
                active.setdefault(key, []).append(aid)
    return active, dispatched, active_ids, assignment_ids, phases, revisions, ended_at


def _lead_live_sources(owner, tenant, client):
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
            lead, rows, older = ProjectDispatchRepository(owner, project, client=client), [], None
            while True:
                cur = page(lead, older)
                rows.extend(r for r in cur['rows']
                            if r['request'].get('coordinatorId') == binding['conversationId']
                            and r['request'].get('projectPath') == lead.project
                            and r['grant'].get('owner') == owner and r['grant'].get('tenant') == tenant
                            and r['grant'].get('bindingRevision') == binding['revision']
                            and r['request'].get('profile', {}).get('mode') != 'coordinator')
                older = cur['olderCursor']
                if older is None:
                    break
            for row, s in zip(rows, worker_summaries(lead, rows)):
                if s['status'] in ('queued', 'pending', 'running'):
                    yield binding['conversationId'], row['request']['authorizationSource']
        if cursor is None:
            return


def _source_identity(source):
    res = _rb.call('continuation', {'action': 'source_identity', 'source': source})
    return tuple(res) if res is not None else None


def _routed_request_sources(repository, router_id, tenant):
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
        fwd = origin.get('forwardedFrom') if isinstance(origin, dict) else None
        if isinstance(fwd, dict) and fwd.get('conversationId') == router_id:
            if (ident := _source_identity(fwd)) is not None:
                sources.add(ident)
    return sources


def _routed_keys(sources, outcomes):
    return {o['key'] for o in outcomes if o.get('sourceIdentity') in sources}


def _history_pages(history, group):
    tasks, cursor = [], None
    while True:
        cur = history.read(group=group, cursor=cursor)
        tasks.extend(cur['tasks'])
        cursor = cur['nextCursor']
        if cursor is None:
            return tasks


def _history_keys(task):
    from lib.conversations.coordinator_task_history import title_key
    return {task['key'], title_key(task['title']), *(title_key(t) for t in task.get('formerTitles') or ())}


def _ownership(repository, assignment, tasks, binding_rows):
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.coordinator_task_history import CoordinatorTaskHistory, fold_boards, transcript_boards
    prog = CoordinatorTaskProgress(repository.owner, repository.project, client=repository.client,
                                   clock=repository.clock, bindings=repository.binding_repository)
    scope, _, head = prog.current()
    if not _matches_wake(scope, assignment):
        return None
    current_keys = set((head or {}).get('taskKeys') or ())
    requests = [r for r in binding_rows if r['request'].get('profile', {}).get('mode') == 'coordinator']
    rows = [r for r in binding_rows if r['request'].get('profile', {}).get('mode') != 'coordinator']
    tracked = {t['blocker']['assignmentId'] for t in tasks if isinstance(t.get('blocker'), dict)
               and t['blocker'].get('kind') == 'active_dispatch' and isinstance(t['blocker'].get('assignmentId'), str)}
    active, dispatched, active_ids, assignment_ids, phases, revisions, ended_at = _task_links(
        repository, rows, tracked_ids=tracked)
    history = CoordinatorTaskHistory(repository.owner, repository.project, client=repository.client,
                                     clock=repository.clock, bindings=repository.binding_repository)
    page = history.read(group='dropped')
    recorded = page.get('recorded', True)
    dropped = [t for t in page['tasks'] if t['key'] not in current_keys]
    cursor = page['nextCursor']
    while cursor is not None:
        cur = history.read(group='dropped', cursor=cursor)
        dropped.extend(t for t in cur['tasks'] if t['key'] not in current_keys)
        cursor = cur['nextCursor']
    if not recorded and scope is not None:
        boards = [b for b in transcript_boards(scope) if b['revision'] <= (head or {}).get('board', {}).get('revision', 0)]
        records, _ = fold_boards(scope, boards)
        for key, rec in records.items():
            if key not in current_keys and rec['status'] in _OPEN and rec.get('departedAt'):
                dropped.append({'key': key, 'title': rec['title'], 'status': rec['status'], 'historicalOnly': True})
    recorded_keys = set()
    if recorded and scope is not None:
        for group in ('in_progress', 'pending', 'completed', 'cancelled'):
            recorded_keys.update(k for t in _history_pages(history, group) for k in _history_keys(t))
    merged = {t['key']: t for t in dropped}
    for t in _stated_outcomes(repository, requests, recorded_keys):
        merged.setdefault(t['key'], dict(t, historicalOnly=True))
    routed = _routed_keys(_routed_request_sources(repository, assignment['request']['coordinatorId'],
                                                  assignment['grant']['tenant']), merged.values())
    if not _matches_wake(prog._scope()[0], assignment):
        return None
    own = _outcome_ownership(tasks, active, list(merged.values()), routed)
    own.update(dispatched=dispatched, activeIds=active_ids, assignmentIds=assignment_ids,
               phases=phases, revisions=revisions, endedAt=ended_at)
    return own


def _stated_outcomes(repository, requests, recorded_keys):
    from lib.conversations.coordinator_task_history import boards_from_rounds, fold_boards, title_key
    value, _ = repository._load()
    settlements = {r['sourceAttemptId'] for r in value.get('coordinatorSettlements', [])}
    outcomes = {}
    for row in requests:
        if row.get('execution') is None:
            continue
        turn = repository.turn_get(row['request']['recipientId'], row['execution']['turnId'], user_id=repository.owner)
        if not isinstance(turn, dict):
            continue
        origin = row['request']['delegation']['attemptId']
        scope = {'owner': repository.owner, 'projectPath': repository.project,
                 'coordinatorId': row['request']['coordinatorId'], 'bindingRevision': row['grant']['bindingRevision']}
        boards = boards_from_rounds(list(turn.get('toolRounds') or ()))
        records, _ = fold_boards(scope, boards)
        for key, rec in records.items():
            if rec['status'] in _OPEN and rec.get('departedAt') and key not in recorded_keys and title_key(rec['title']) not in recorded_keys:
                outcomes.setdefault(key, {'key': key, 'title': rec['title'], 'status': rec['status']})
        if not boards and origin not in settlements:
            src = row['request']['authorizationSource']
            ident, text = _source_identity(src), _source_request(repository, src)
            if text:
                outcomes.setdefault(('request', origin, ident), {'key': 'request:' + row['id'], 'title': text,
                                                                 'status': 'in_progress', 'sourceIdentity': ident})
    return list(outcomes.values())


def _source_request(repository, source):
    if 'ownerDelegation' in source:
        return ''
    turn = repository.turn_get(source['conversationId'], source['turnId'], user_id=repository.owner)
    if 'guidanceId' in source:
        from lib.project_dispatch.delegation import answered_question
        ans = answered_question((turn or {}).get('projection'), source['guidanceId'])
        turn = {'projection': {'content': ans['guidanceResponse'] if ans else ''}}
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
    try:
        return read()
    except Exception as error:
        logger.warning('[Coordinator] continuation context: %s unreadable: %s', what, type(error).__name__, exc_info=True)
        lines.append('(' + what + _UNREADABLE + type(error).__name__ + '; read it yourself before relying on it.)')
        return None


def _blocker_wait(blocker):
    return _rb.call('continuation', {'action': 'blocker_wait', 'blocker': blocker})


def _task_is_limit(task):
    return bool(_rb.call('continuation', {'action': 'task_is_limit', 'task': task}))


def _generic_action(action):
    return bool(_rb.call('continuation', {'action': 'generic_action', 'text': action}))


def _row_is_idle(task, links, active_ids, assignment_ids=None, phases=None, revisions=None):
    return bool(_rb.invoke('continuation', 'row_is_idle',
        task=task, links=[[a, p] for a, p in (links or ())], active_ids=list(active_ids or ()),
        assignment_ids=list(assignment_ids) if assignment_ids is not None else None,
        phases=dict(phases) if phases is not None else None,
        revisions=dict(revisions) if revisions is not None else None))


def _continuation_wake_times(repository, binding_rows):
    times = []
    for row in binding_rows:
        if row['request'].get('coordinatorWake'):
            aid = (row.get('execution') or {}).get('attemptId')
            att = repository.get_attempt(aid) if aid else None
            if att and att.get('createdAt'):
                times.append(int(att['createdAt']))
    return times


def _stale_in_progress_lines(tasks, ownership, wake_times):
    dispatched = ownership.get('dispatched') if ownership else None
    if dispatched is None or not tasks:
        return []
    return _rb.invoke('continuation', 'stale_in_progress_lines',
        tasks=list(tasks), active=dict(ownership.get('active') or {}),
        dispatched={k: [[a, p] for a, p in v] for k, v in dispatched.items()},
        active_ids=list(ownership.get('activeIds') or ()),
        assignment_ids=list(ownership['assignmentIds']) if ownership.get('assignmentIds') is not None else None,
        phases=dict(ownership.get('phases') or {}), wake_times=list(wake_times) if wake_times is not None else None,
        ended_at=dict(ownership.get('endedAt') or {}))


def _board_task_line(task, dispatched, assignment_ids, active_ids, wake_times, phases=None, revisions=None, ended_at=None):
    return _rb.invoke('continuation', 'board_task_line', task=task,
        dispatched={k: [[a, p] for a, p in v] for k, v in dispatched.items()} if dispatched is not None else None,
        assignment_ids=list(assignment_ids) if assignment_ids is not None else None,
        active_ids=list(active_ids) if active_ids is not None else None,
        wake_times=list(wake_times) if wake_times is not None else None,
        phases=dict(phases) if phases is not None else None,
        revisions=dict(revisions) if revisions is not None else None,
        ended_at=dict(ended_at) if ended_at is not None else None)


def _task_key_suffix(task):
    return ' (task key ' + task['key'] + ')' if task.get('key') and not task.get('historicalOnly') else ''


def _json_ownership(own):
    if own is None:
        return None
    return {
        'active': dict(own.get('active') or {}),
        'unknown': list(own.get('unknown') or ()),
        'dropped': list(own.get('dropped') or ()),
        'dispatched': {k: [[a, p] for a, p in v] for k, v in (own.get('dispatched') or {}).items()} if own.get('dispatched') is not None else None,
        'activeIds': list(own['activeIds']) if own.get('activeIds') is not None else None,
        'assignmentIds': list(own['assignmentIds']) if own.get('assignmentIds') is not None else None,
        'phases': dict(own['phases']) if own.get('phases') is not None else None,
        'revisions': dict(own['revisions']) if own.get('revisions') is not None else None,
        'endedAt': dict(own['endedAt']) if own.get('endedAt') is not None else None,
    }


def continuation_context(repository, assignment) -> str:
    req, init_lines = assignment['request'], []
    tasks = _read('Your task board', lambda: _board(repository, assignment), init_lines)
    binding_rows = _read('Your assignments', lambda: _binding_rows(repository, assignment), init_lines)
    ownership = (_read('Outcome ownership', lambda: _ownership(repository, assignment, tasks, binding_rows), init_lines)
                 if tasks is not None and binding_rows is not None else None)
    wake_times = excerpt = excerpt_err = None
    if tasks:
        try:
            wake_times = _continuation_wake_times(repository, binding_rows) if binding_rows is not None else None
        except Exception as error:
            logger.warning('[Coordinator] continuation context: continuation turns unreadable: %s', type(error).__name__, exc_info=True)
    elif tasks is not None:
        el = []
        excerpt = _read("The owner's request", lambda: _source_request(repository, req['authorizationSource']), el)
        excerpt_err = el[0] if el else None
    ql, wl, ll = [], [], []
    questions = _read('Your open owner questions', lambda: _questions(repository, req['coordinatorId']), ql)
    workers = _read('Worker states', lambda: _workers(repository, assignment, binding_rows), wl)
    loops = _read('Pending independent reviews', lambda: _pending_review_loops(repository, assignment), ll)
    return _rb.invoke('domain_batch2_ops', 'render_continuation_sections',
        initial_lines=init_lines, tasks=tasks, ownership=_json_ownership(ownership), wake_times=wake_times,
        empty_board_turn_id=req['authorizationSource']['turnId'], empty_board_excerpt=excerpt, excerpt_error=excerpt_err,
        questions=questions, questions_error=ql[0] if ql else None,
        workers=[list(w) for w in workers] if workers is not None else None, workers_error=wl[0] if wl else None,
        loops=loops, loops_error=ll[0] if ll else None)


def _pending_review_loops(repository, assignment):
    from . import review_loops
    req, grant = assignment['request'], assignment['grant']
    return review_loops.pending_for_scope({
        'user_id': repository.owner, 'project_path': repository.project, 'conversation_id': req['coordinatorId'],
        'binding_revision': grant.get('bindingRevision'), 'tenant_id': grant.get('tenant')})


def _review_loop_line(loop, known):
    return _rb.invoke('continuation', 'review_loop_line',
        loop_obj=loop, known_workers=list(known) if known is not None else None)


def continuation_context_subject(text: str) -> str | None:
    return _rb.invoke('continuation', 'continuation_context_subject', text=text)


def _undispatched_wake_reply(turn):
    return bool(_rb.invoke('continuation', 'undispatched_wake_reply', turn=turn))


def _plain_wake_input(turn):
    if (turn.get('kind') != 'input' or turn.get('actor') != 'virtual_user' or turn.get('status') != 'completed'
            or (turn.get('settlement') or {}).get('cause') != 'orchestration_generated'):
        return None
    from lib.turn_initiation import INITIATOR_BRAIN, resolve_turn_initiator
    if resolve_turn_initiator(turn) != INITIATOR_BRAIN:
        return None
    proj = turn.get('projection') or {}
    content = proj.get('content')
    if not isinstance(content, str) or HEADER not in content or any(proj.get(k) for k in (
            'attachments', 'images', 'videos', 'pdfTexts', 'replyQuote', 'replyQuotes',
            'convRefTexts', 'planExecution', 'usageRecovery')):
        return None
    parts = _rb.call('continuation', {'action': 'split_wake_content', 'content': content})
    if parts is None:
        return None
    from lib.project_dispatch.continuation import CONTINUATION_BRIEF_MARK
    from lib.project_dispatch.delegation import WORKER_INPUT_SOURCE_TAIL, worker_input_brief
    brief = parts[0]
    if CONTINUATION_BRIEF_MARK not in brief or not brief.endswith(WORKER_INPUT_SOURCE_TAIL) or worker_input_brief(brief) is None:
        return None
    return tuple(parts)


_REPLAY_PROJ_KEYS = ('content', 'thinking', 'toolRounds', 'toolSummary', 'apiRounds', 'images',
                     '_responsesItems', '_anthropicContentBlocks', '_userSteerInjects', 'segments', 'activityTimeline')


def replay_wake_inputs(rows, *, target_turn_id):
    if not rows:
        return rows
    plain_parts = [list(p) if (p := _plain_wake_input(t)) is not None else None for t in rows]
    slim = [{
        'turnId': t.get('turnId'), 'kind': t.get('kind'), 'actor': t.get('actor'),
        'parentTurnId': t.get('parentTurnId'), 'laneId': t.get('laneId'), 'status': t.get('status'),
        'currentAttemptId': t.get('currentAttemptId'), 'toolRounds': bool(t.get('toolRounds')),
        'settlement': t.get('settlement'),
        'projection': ({k: t['projection'][k] for k in _REPLAY_PROJ_KEYS if k in t['projection']}
                       if isinstance(t.get('projection'), dict) else None),
    } for t in rows]
    plan = _rb.invoke('continuation', 'replay_wake_inputs_apply',
                      rows=slim, plain_parts=plain_parts, target_turn_id=target_turn_id)
    if not plan.get('changed'):
        return rows
    return [({**rows[e['index']], 'projection': {**rows[e['index']]['projection'], 'content': e['content']}}
             if 'content' in e else rows[e['index']]) for e in plan['entries']]
