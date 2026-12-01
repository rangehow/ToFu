"""Watchdog health snapshot: deterministic, owner-scoped facts for one review.

Responsibility: project what existing owners already record into one bounded
view, with no model call and no side effect: the Global Router and a page of
Project Routers (availability, last activity, open signals, the main lane's
newest Turn, whether the lead is stalled) with only the Workers that need their
lead (objective, phase, last activity time and the settled Turn's error) and a
count of the running ones; outbox items in ``failed`` or ``unknown``; channel
account and bridge health; and a page of open fault signals. Pages follow the
project dispatch history page bound, like get_router_projects; Workers come
from each project's newest history page.

A lead is stalled (docs/ROUTER.md R7) when its main lane is idle (the newest
main-lane Turn is settled) while a Worker of its binding needs it: a result
awaiting review, a held delivery, or a Worker that ended after the lead's newest
Turn settled. Structural facts only, no time threshold; ``lead_router_entry``
is the one predicate the snapshot and ``resume_stalled_continuation`` share.

Entry points: health_snapshot(owner, *, after_id=None, signals_after_id=None,
client=None), lead_router_entry(owner, project, binding), lead_lane(owner,
conversation_id), needs_review(snapshot).
Dependencies: project_coordination, project_dispatch (history, continuation
summaries), turn_lifecycle, channels (store, each channel's supervisor), router.home,
router.watchdog (binding, signals).
"""
from __future__ import annotations

from collections.abc import Mapping
import hashlib
import json
import time

from lib.storage.errors import StorageError

from .signals import FaultSignals, UNHEALTHY_CHANNEL_STATES, _bounded

# The supervisor hosting each built-in contract channel (channels_v1 Channel
# enum); an overlay channel's comes from its installed adapter
# (lib.channels.adapters), e.g. 大象.
CHANNEL_SUPERVISORS = {'github': 'lib.channels.github.supervisor',
                       'wecom': 'lib.channels.wecom.supervisor', 'qq': 'lib.channels.qq.supervisor',
                       'wechat': 'lib.channels.wechat.supervisor'}


def _last_activity(owner: int, conversation_id: str, client) -> int | None:
    from lib.conversations.repository import ConversationRepository
    snapshot = ConversationRepository(client).get(conversation_id, user_id=owner, include_messages=False)
    metadata = getattr(snapshot, 'metadata', None) or {}
    value = metadata.get('updated_at')
    return value if isinstance(value, int) else None


def _turn_facts(repository, conversation_id: str, turn_id: str) -> dict:
    turn = repository.turn_get(conversation_id, turn_id, user_id=repository.owner,
                               include_projection=False)
    facts = {'last_activity_at': turn.get('updatedAt')}
    error = (turn.get('settlement') or {}).get('error')
    if isinstance(error, Mapping) and error.get('kind'):
        facts['error'] = {'kind': str(error['kind'])[:64], 'detail': _bounded('detail', error.get('detail')),
                          **({'hint': _bounded('hint', error['hint'])} if error.get('hint') else {})}
    return facts


# Worker phases (continuation.worker_phase) that need their lead. Each counts only when it
# is new to the lead: its result (or held receipt) settled after the lead's newest Turn did.
# An idle lead that already saw a result and left it is not stalled; its continuation's own
# stall rule owns that choice.
_NEEDS_LEAD = frozenset({'needs_review', 'held', 'ended', 'interrupted'})
_ACTIONABLE_BOARD_STALL_PHASES = frozenset({'ready_to_dispatch', 'ended', 'delivered'})
_ACTIVE_BOARD_PHASES = frozenset({'queued', 'active', 'awaiting_review', 'awaiting_delivery', 'held'})


def _settled_ms(attempt) -> int | None:
    stamp = attempt.get('settledAt') if isinstance(attempt, Mapping) else None
    return stamp if isinstance(stamp, int) else None


def lead_lane(owner: int, conversation_id: str) -> dict:
    """The lead's newest main-lane Turn: idle when it is settled (or there is none)."""
    from lib.turn_lifecycle import TERMINAL_STATUSES, get_attempt, iter_turns_newest_first
    latest = next((turn for turn in iter_turns_newest_first(conversation_id, user_id=owner, light=True)
                   if turn.get('laneId', 'main') == 'main'), None)
    if latest is None:
        return {'idle': True, 'turn_id': None, 'status': None, 'settled_at': None}
    idle = latest.get('status') in TERMINAL_STATUSES
    settled_at = None
    if idle:
        attempt = get_attempt(latest['currentAttemptId'], user_id=owner) if latest.get('currentAttemptId') else None
        settled_at = _settled_ms(attempt) or latest.get('updatedAt')
    return {'idle': idle, 'turn_id': latest.get('turnId'), 'status': latest.get('status'),
            'settled_at': settled_at}


def _result_settled_at(repository, row, phase: str) -> int | None:
    """When this Worker's result reached its lead: the held receipt's write, else the Attempt's settlement."""
    attempt = repository.get_attempt(row['execution']['attemptId']) if row.get('execution') else None
    if phase == 'held':
        from lib.project_dispatch.publication import delivery_workspace
        workspace = delivery_workspace(row, attempt)
        if workspace is not None:
            found = repository.get_workspace(workspace[0], workspace[1], user_id=repository.owner)
            stamp = (((found or {}).get('origin') or {}).get('delivery') or {}).get('updatedAt')
            if isinstance(stamp, (int, float)) and not isinstance(stamp, bool):
                return int(stamp * 1000)
    return _settled_ms(attempt)


def _workers(owner: int, project: str, binding: dict, lane: dict, client) -> dict:
    """Workers of this binding epoch that need their lead, from the newest history page."""
    from lib.project_dispatch.continuation import worker_phase, worker_summaries
    from lib.project_dispatch.repository import ProjectDispatchRepository
    repository = (ProjectDispatchRepository(owner, project) if client is None
                  else ProjectDispatchRepository(owner, project, client=client))
    page = repository.history_page(None)
    rows = [row for row in page['rows']
            if row['request']['coordinatorId'] == binding['conversationId']
            and row['grant'].get('bindingRevision') == binding['revision']
            and row['request'].get('profile', {}).get('mode') != 'coordinator']
    workers, running = [], 0
    for row, summary in zip(rows, worker_summaries(repository, rows)):
        phase = worker_phase(summary)
        if phase == 'running':
            running += 1
        # A running lead handles its own Workers.
        if phase not in _NEEDS_LEAD or not lane['idle']:
            continue
        settled_at = _result_settled_at(repository, row, phase)
        if lane['settled_at'] is not None and (settled_at is None or settled_at <= lane['settled_at']):
            continue
        entry = {'assignment_id': summary['assignment_id'], 'conversation_id': summary['conversation_id'],
                 'objective': summary['title'], 'status': summary['status'], 'phase': phase,
                 'request_turn_id': row['request']['authorizationSource']['turnId']}
        delivery = summary.get('delivery') or {}
        if phase == 'held':
            entry['delivery'] = {'status': delivery['status'], 'reason': delivery.get('reason') or ''}
        execution = row.get('execution')
        if execution:
            entry.update(_turn_facts(repository, summary['conversation_id'], execution['turnId']))
        entry['result_settled_at'] = settled_at
        workers.append(entry)
    return {'workers': workers, 'running_workers': running,
            'workers_coverage': 'complete' if page.get('olderCursor') is None else 'newest_page'}


def _board_progress(owner: int, project: str, binding: dict, client, *, tenant_id: str | None = None) -> dict | None:
    """Bounded summary of one lead's task board and positively actionable backlog, or None."""
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.identity import PrincipalContext
    from lib.project_dispatch.history import PAGE_ROWS
    progress = (CoordinatorTaskProgress(owner, project) if client is None
                else CoordinatorTaskProgress(owner, project, client=client))
    try:
        scope, _, head = progress.current()
    except (StorageError, ValueError, PermissionError):
        return None
    if (head is None or scope is None
            or scope.get('coordinatorId') != binding['conversationId']
            or scope.get('bindingRevision') != binding['revision']):
        return None
    principal = PrincipalContext.user(subject_id=f'user:{owner}', owner_user_id=owner,
                                      tenant_id=tenant_id, scopes={'chat'})
    try:
        state = progress.read(principal=principal)
    except (StorageError, ValueError, PermissionError):
        return None
    board = (state or {}).get('board')
    evidence_rows = (state or {}).get('progressEvidence')
    if not isinstance(board, Mapping) or not isinstance(evidence_rows, list):
        return None
    tasks = board.get('tasks') or []
    if len(tasks) != len(evidence_rows):
        return None
    in_progress_total = 0
    in_progress_active = 0
    stalled_in_progress = 0
    unverified_in_progress = 0
    ready_to_dispatch_pending = 0
    actionable = []
    newest_stall_at = None
    for task, evidence in zip(tasks, evidence_rows):
        status = task.get('status')
        phase = evidence.get('phase')
        if status == 'in_progress':
            in_progress_total += 1
            if phase in _ACTIVE_BOARD_PHASES:
                in_progress_active += 1
            elif phase in _ACTIONABLE_BOARD_STALL_PHASES:
                stalled_in_progress += 1
                last_at = evidence.get('lastEvidenceAt')
                if isinstance(last_at, int) and (newest_stall_at is None or last_at > newest_stall_at):
                    newest_stall_at = last_at
                item = {'task_key': evidence['taskKey'], 'title': str(task.get('title') or '')[:160],
                        'status': status, 'phase': phase}
                if evidence.get('assignmentId'):
                    item['assignment_id'] = evidence['assignmentId']
                if isinstance(last_at, int):
                    item['last_evidence_at'] = last_at
                actionable.append(item)
            elif phase == 'unverified':
                unverified_in_progress += 1
        elif status == 'pending' and phase == 'ready_to_dispatch':
            ready_to_dispatch_pending += 1
            item = {'task_key': evidence['taskKey'], 'title': str(task.get('title') or '')[:160],
                    'status': status, 'phase': phase}
            if evidence.get('assignmentId'):
                item['assignment_id'] = evidence['assignmentId']
            actionable.append(item)
    return {
        'revision': board.get('revision'),
        'in_progress_total': in_progress_total,
        'in_progress_active': in_progress_active,
        'stalled_in_progress': stalled_in_progress,
        'unverified_in_progress': unverified_in_progress,
        'ready_to_dispatch_pending': ready_to_dispatch_pending,
        'actionable_tasks': actionable[:PAGE_ROWS],
        'actionable_tasks_truncated': len(actionable) > PAGE_ROWS,
        'newest_stall_at': newest_stall_at,
    }


def _latest_turn_from_watchdog(owner: int, conversation_id: str, lane: dict) -> bool:
    """Whether the lead's newest settled Turn was already triggered by this owner's Watchdog."""
    turn_id = lane.get('turn_id')
    if not turn_id:
        return False
    from lib.turn_lifecycle import LifecycleNotFound, get_turn
    from .binding import router_watchdog
    try:
        watchdog = router_watchdog(owner, create=False)
    except (StorageError, ValueError, PermissionError):
        return False
    if watchdog.get('availability') != 'available':
        return False
    watchdog_id = watchdog['conversationId']
    try:
        latest = get_turn(conversation_id, turn_id, user_id=owner, include_projection=False)
        input_id = latest.get('parentTurnId') or turn_id
        trigger = get_turn(conversation_id, input_id, user_id=owner, include_projection=True)
    except (LifecycleNotFound, StorageError, ValueError, PermissionError):
        return False
    origin = ((trigger or {}).get('projection') or {}).get('origin')
    return (isinstance(origin, Mapping)
            and origin.get('initiator') == 'peer'
            and origin.get('sourceConversationId') == watchdog_id)


def _router(owner: int, project: str, binding: dict, signals: list[dict], client, *,
            tenant_id: str | None = None) -> dict:
    entry = {'project_path': project, 'conversation_id': binding['conversationId'],
             'binding_revision': binding['revision'], 'availability': binding['availability'],
             'open_signal_ids': [signal['signalId'] for signal in signals
                                 if signal['subject'].get('conversationId') == binding['conversationId']]}
    if binding['availability'] != 'available':
        return entry
    try:
        entry['last_activity_at'] = _last_activity(owner, binding['conversationId'], client)
        lane = lead_lane(owner, binding['conversationId'])
        entry['lead_turn'] = {key: lane[key] for key in ('turn_id', 'status', 'settled_at')}
        entry.update(_workers(owner, project, binding, lane, client))
    except (StorageError, ValueError, PermissionError) as error:
        # One damaged project must not hide the others; the gap is explicit.
        entry['activity_error'] = str(error)
        return entry
    board = _board_progress(owner, project, binding, client, tenant_id=tenant_id)
    if board is not None:
        entry['board_progress'] = board
    board_stalled = False
    if lane['idle'] and board and (board['stalled_in_progress'] or board['ready_to_dispatch_pending']):
        newest = board.get('newest_stall_at')
        fresh_after_turn = newest is not None and (lane['settled_at'] is None or newest > lane['settled_at'])
        stranded_idle = (entry.get('running_workers', 0) == 0
                         and not _latest_turn_from_watchdog(owner, binding['conversationId'], lane))
        board_stalled = fresh_after_turn or stranded_idle
    if lane['idle'] and (entry['workers'] or board_stalled):
        parts = []
        if entry['workers']:
            phases = sorted({worker['phase'] for worker in entry['workers']})
            parts.append(f'{len(entry["workers"])} Worker(s) need it ({", ".join(phases)})')
        if board_stalled:
            counts = []
            if board['stalled_in_progress']:
                counts.append(f'{board["stalled_in_progress"]} stalled in_progress')
            if board['ready_to_dispatch_pending']:
                counts.append(f'{board["ready_to_dispatch_pending"]} ready_to_dispatch pending')
            parts.append(f'the task board has {", ".join(counts)} task(s) with '
                         f'{entry.get("running_workers", 0)} running Worker(s)')
        entry['stalled'] = True
        entry['stall_reason'] = (
            f'The lead\u2019s main lane is idle (newest Turn {lane["turn_id"] or "none"} is '
            f'{lane["status"] or "absent"}) while {" and ".join(parts)}.')
    return entry


def lead_router_entry(owner: int, project: str, binding: dict, *, client=None,
                      tenant_id: str | None = None) -> dict:
    """One lead's snapshot entry, read fresh from durable state (``stalled`` when it is)."""
    return _router(owner, project, binding, [], client, tenant_id=tenant_id)


def channel_health(channel: str, account: dict, bridge: str, *, bridge_scope: str = 'owner') -> dict:
    """One channel's health: its durable session state plus the bridge state.

    ``state`` is what the hosted session last wrote; ``connected`` alone is
    never sendable. ``can_send`` needs a live bridge *and* a connected
    session, and a refusal names the owner's own recovery. A reader process
    that cannot verify the bridge reports ``unknown``, never healthy.
    ``bridge_scope`` says whether ``bridge`` is owner-wide (checked here and
    in the resident host) or only this process's own view.
    """
    from lib.channels.model import BOT_CHANNELS, CHANNEL_TRAITS
    status = account.get('status') or {}
    state = status.get('state') or 'disabled'
    enabled = bool(account.get('enabled'))
    can_send = enabled and bridge == 'running' and state == 'connected'
    refusal = None
    if not enabled:
        refusal = {'code': 'channel_disabled',
                   'recovery': 'Enable the channel in 设置 → 消息平台 before sending.'}
    elif bridge not in ('running', 'unknown'):
        label = CHANNEL_TRAITS[channel]['label'] if channel in CHANNEL_TRAITS else channel
        if channel in BOT_CHANNELS and state in ('error', 'disconnected', 'starting'):
            recovery = ('If the bot supervisor is running, it can restart the session on its next '
                        'maintenance tick; inspect the hosting and status. A network error is not '
                        'proof that the login expired.')
        else:
            recovery = (f'Inspect {label} hosting and status in 设置 → 消息平台 → {label}.')
        refusal = {'code': 'channel_bridge_not_hosted', 'recovery': recovery}
    elif bridge == 'unknown':
        refusal = {'code': 'channel_bridge_unverified',
                   'recovery': 'This process cannot verify a hosted channel bridge; treat the channel as '
                               'not sendable until a hosting process answers.'}
    elif state != 'connected':
        refusal = {'code': 'channel_session_not_connected',
                   'detail': status.get('detail') or state}
    return {'channel': channel, 'enabled': enabled, 'state': state, 'detail': status.get('detail') or '',
            'since_ms': status.get('updatedAtMs'), 'connected_at_ms': status.get('connectedAtMs'),
            'bridge': bridge, 'bridge_scope': bridge_scope, 'can_send': can_send, 'send_refusal': refusal}


def _channels(owner: int, client) -> tuple[list[dict], list[dict]]:
    from lib.channels.model import CHANNELS
    from lib.channels.outbox import bridge_state
    from lib.channels.store import ChannelStore
    store = ChannelStore(owner) if client is None else ChannelStore(owner, client=client)
    channels = []
    for channel in CHANNELS:
        account = store.account(channel)
        if not account:
            continue
        if channel in CHANNEL_SUPERVISORS:
            # The account's status is durable, but bridge hosting is a live executor fact:
            # ask this process and the resident owner, never this process alone.
            bridge = bridge_state(owner, channel)
            channels.append(channel_health(channel, account, bridge))
        else:
            from lib.channels.adapters import channel_adapter
            adapter = channel_adapter(channel)
            if adapter is None:
                continue
            # An overlay adapter's bridge_state is its own process's view; publish that scope.
            bridge = adapter.supervisor.bridge_state(owner)
            channels.append(channel_health(channel, account, bridge, bridge_scope='process'))
    outbox = [{'item_id': item.id, 'thread': item.thread, 'state': item.state, 'error': item.error or '',
               'errorDetail': item.extra.get('errorDetail') or '',
               'attempt_at_ms': item.attempt_at_ms, 'queued_at_ms': item.queued_at_ms}
              for item in store.active_outbox() if item.state in ('failed', 'unknown')] if channels else []
    return channels, outbox


def health_snapshot(owner: int, *, after_id: str | None = None, signals_after_id: str | None = None,
                    client=None, tenant_id: str | None = None) -> dict:
    """One page of the owner's router health; the first page also carries the Global Router."""
    from lib.conversations.project_coordination import NAMESPACE, ProjectCoordinationRepository
    from lib.project_dispatch.history import PAGE_ROWS
    from lib.router.home import is_router_home, router_home_location
    from .binding import is_watchdog_location
    bindings = (ProjectCoordinationRepository(owner) if client is None
                else ProjectCoordinationRepository(owner, client=client))
    owner = bindings.user_id
    storage = client
    if storage is None:
        from lib.storage import get_storage_client
        storage = get_storage_client
    signal_page = FaultSignals(owner, client=client).open_page(signals_after_id)
    signals = signal_page['signals']
    snapshot = {'generated_at': int(time.time() * 1000), 'global_router': None}
    if after_id is None:
        home = router_home_location(owner)
        router = bindings.read(home)
        if router['availability'] != 'unbound':
            snapshot['global_router'] = _router(owner, home, router, signals, client, tenant_id=tenant_id)
    prefix = f'{owner}:'
    rows = storage().query('record.list', {'namespace': NAMESPACE, 'prefix': prefix,
                                           'after_key': prefix + after_id if after_id else '',
                                           'limit': PAGE_ROWS + 1})
    if not isinstance(rows, list) or len(rows) > PAGE_ROWS + 1:
        raise StorageError('database_integrity', 'Invalid coordination binding page')
    projects = []
    for row in rows[:PAGE_ROWS]:
        value = row.get('value') if isinstance(row, Mapping) else None
        if (not isinstance(row.get('key'), str) or not row['key'].startswith(prefix)
                or not isinstance(value, Mapping) or value.get('user_id') != owner
                or not isinstance(value.get('projectPath'), str)):
            raise StorageError('database_integrity', 'Coordination binding page escaped its owner')
        project = value['projectPath']
        if is_router_home(owner, project) or is_watchdog_location(owner, project):
            continue
        projects.append(_router(owner, project, bindings.read(project), signals, client, tenant_id=tenant_id))
    snapshot['projects'] = projects
    snapshot['next_cursor'] = rows[PAGE_ROWS - 1]['key'][len(prefix):] if len(rows) > PAGE_ROWS else None
    snapshot['channels'], snapshot['outbox'] = _channels(owner, client)
    snapshot['open_signals'] = signals
    snapshot['open_signals_next_cursor'] = signal_page['next_cursor']
    return snapshot


def needs_review(snapshot: dict) -> dict:
    """Counts that make a periodic review worth a model turn; all zero means skip."""
    routers = ([snapshot['global_router']] if snapshot.get('global_router') else []) + snapshot['projects']
    # Healthy progress is not a fault: a running lead handles its own Workers.
    return {
        'stalled_leads': sum(bool(router.get('stalled')) for router in routers),
        'open_signals': len(snapshot['open_signals']) + bool(snapshot['open_signals_next_cursor']),
        'outbox_attention': len(snapshot['outbox']),
        'unhealthy_channels': sum(channel['enabled'] and (
            channel['state'] in UNHEALTHY_CHANNEL_STATES
            or (channel.get('bridge_scope') == 'owner'
                and channel.get('bridge') in ('not_hosted', 'stopped')))
            for channel in snapshot['channels']),
        'unreadable_routers': sum('activity_error' in router for router in routers),
    }


def _evidence_text(value) -> str:
    return '' if value is None else str(value)


def _router_evidence(router: dict) -> dict:
    """One router's review-relevant facts, without volatile activity stamps."""
    entry = {
        'id': _evidence_text(router.get('conversation_id') or router.get('project_path')),
        'availability': _evidence_text(router.get('availability')),
        'activity_error': _evidence_text(router.get('activity_error')),
    }
    if not router.get('stalled'):
        return entry
    board = router.get('board_progress') or {}
    entry.update({
        'stalled': True,
        'stall_reason': _evidence_text(router.get('stall_reason')),
        'lead_turn': router.get('lead_turn') or {},
        'workers': sorted(
            (_evidence_text(worker.get('assignment_id')), _evidence_text(worker.get('conversation_id')),
             _evidence_text(worker.get('phase')), _evidence_text(worker.get('status')),
             _evidence_text(worker.get('result_settled_at')))
            for worker in router.get('workers') or []),
        'board': {
            'revision': board.get('revision'),
            'stalled_in_progress': board.get('stalled_in_progress'),
            'ready_to_dispatch_pending': board.get('ready_to_dispatch_pending'),
            'newest_stall_at': board.get('newest_stall_at'),
            'actionable': sorted(
                (_evidence_text(task.get('task_key')), _evidence_text(task.get('phase')))
                for task in board.get('actionable_tasks') or []),
        },
    })
    return entry


def _signal_evidence(signals) -> list:
    return sorted(
        (_evidence_text(signal.get('signalId')), _evidence_text(signal.get('source')),
         _evidence_text(signal.get('state')), _evidence_text(signal.get('createdAt')))
        for signal in signals)


def review_fingerprint(owner: int, *, client=None) -> str:
    """A stable digest of every fact a periodic review or re-check judges.

    Volatile activity timestamps are excluded: two reads that differ only in
    scheduling or last-activity time produce the same digest, so a re-check
    armed against one of them has nothing new to show. Every project page and
    every open signal page is covered, so a new signal cannot hide on a later
    page.
    """
    routers, outbox, channels = [], [], []
    cursor = None
    while True:
        page = health_snapshot(owner, after_id=cursor, client=client)
        routers.extend(([page['global_router']] if page.get('global_router') else [])
                       + list(page.get('projects') or []))
        if cursor is None:
            outbox, channels = list(page.get('outbox') or []), list(page.get('channels') or [])
        cursor = page['next_cursor']
        if cursor is None:
            break
    evidence = {
        'routers': sorted((_router_evidence(router) for router in routers),
                          key=lambda entry: (entry['id'], entry['availability'])),
        'signals': _signal_evidence(FaultSignals(owner, client=client).iter_open()),
        'outbox': sorted((_evidence_text(item.get('item_id')), _evidence_text(item.get('state')),
                          _evidence_text(item.get('error')), _evidence_text(item.get('errorDetail')))
                         for item in outbox),
        'channels': sorted((_evidence_text(channel.get('channel')), _evidence_text(channel.get('state')),
                            _evidence_text(channel.get('bridge')))
                           for channel in channels if channel.get('enabled')),
    }
    return hashlib.sha256(json.dumps(evidence, sort_keys=True, separators=(',', ':'),
                                     ensure_ascii=False).encode()).hexdigest()


__all__ = ['CHANNEL_SUPERVISORS', 'channel_health', 'health_snapshot', 'lead_lane', 'lead_router_entry',
           'needs_review', 'review_fingerprint']
