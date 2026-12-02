"""Watchdog health snapshot: deterministic, owner-scoped facts for one review (Rust cutover)."""
from __future__ import annotations

from collections.abc import Mapping
import time

from lib.channels._rust_bridge import call as _rust
from lib.storage.errors import StorageError

from .signals import FaultSignals

CHANNEL_SUPERVISORS = {'github': 'lib.channels.github.supervisor',
                       'wecom': 'lib.channels.wecom.supervisor', 'qq': 'lib.channels.qq.supervisor',
                       'wechat': 'lib.channels.wechat.supervisor'}

_NEEDS_LEAD = frozenset({'needs_review', 'held', 'ended', 'interrupted'})


def _last_activity(owner: int, conversation_id: str, client) -> int | None:
    from lib.conversations.repository import ConversationRepository
    snapshot = ConversationRepository(client).get(conversation_id, user_id=owner, include_messages=False)
    metadata = getattr(snapshot, 'metadata', None) or {}
    value = metadata.get('updated_at')
    return value if isinstance(value, int) else None


def _turn_facts(repository, conversation_id: str, turn_id: str) -> dict:
    turn = repository.turn_get(conversation_id, turn_id, user_id=repository.owner, include_projection=False)
    return _rust('router.watchdog.snapshot.turn_facts', {'turn': turn})['facts']


def _settled_ms(attempt) -> int | None:
    stamp = attempt.get('settledAt') if isinstance(attempt, Mapping) else None
    return stamp if isinstance(stamp, int) else None


def lead_lane(owner: int, conversation_id: str) -> dict:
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
    return _rust('router.watchdog.snapshot.board_progress', {
        'board': (state or {}).get('board'),
        'evidence_rows': (state or {}).get('progressEvidence'),
        'page_rows': PAGE_ROWS,
    })['board_progress']


def _latest_turn_from_watchdog(owner: int, conversation_id: str, lane: dict) -> bool:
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
        entry['activity_error'] = str(error)
        return entry
    board = _board_progress(owner, project, binding, client, tenant_id=tenant_id)
    if board is not None:
        entry['board_progress'] = board
    latest_from_wd = False
    if (lane['idle'] and board and (board['stalled_in_progress'] or board['ready_to_dispatch_pending'])
            and entry.get('running_workers', 0) == 0):
        latest_from_wd = _latest_turn_from_watchdog(owner, binding['conversationId'], lane)
    stall = _rust('router.watchdog.snapshot.evaluate_stall', {
        'lane': lane, 'workers': entry['workers'], 'board': board,
        'running_workers': entry.get('running_workers', 0),
        'latest_from_watchdog': latest_from_wd,
    })
    if stall['stalled']:
        entry['stalled'] = True
        entry['stall_reason'] = stall['stall_reason']
    return entry


def lead_router_entry(owner: int, project: str, binding: dict, *, client=None,
                      tenant_id: str | None = None) -> dict:
    return _router(owner, project, binding, [], client, tenant_id=tenant_id)


def channel_health(channel: str, account: dict, bridge: str, *, bridge_scope: str = 'owner') -> dict:
    from lib.channels.model import BOT_CHANNELS, CHANNEL_TRAITS
    label = CHANNEL_TRAITS[channel]['label'] if channel in CHANNEL_TRAITS else channel
    return _rust('router.watchdog.snapshot.channel_health', {
        'channel': channel, 'account': account, 'bridge': bridge, 'bridge_scope': bridge_scope,
        'label': label, 'is_bot': channel in BOT_CHANNELS,
    })['health']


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
            channels.append(channel_health(channel, account, bridge_state(owner, channel)))
        else:
            from lib.channels.adapters import channel_adapter
            adapter = channel_adapter(channel)
            if adapter is None:
                continue
            channels.append(channel_health(channel, account, adapter.supervisor.bridge_state(owner),
                                           bridge_scope='process'))
    outbox = [{'item_id': item.id, 'thread': item.thread, 'state': item.state, 'error': item.error or '',
               'errorDetail': item.extra.get('errorDetail') or '',
               'attempt_at_ms': item.attempt_at_ms, 'queued_at_ms': item.queued_at_ms}
              for item in store.active_outbox() if item.state in ('failed', 'unknown')] if channels else []
    return channels, outbox


def health_snapshot(owner: int, *, after_id: str | None = None, signals_after_id: str | None = None,
                    client=None, tenant_id: str | None = None) -> dict:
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
    return _rust('router.watchdog.snapshot.needs_review', {'snapshot': snapshot})['counts']


def _router_evidence(router: dict) -> dict:
    return _rust('router.watchdog.snapshot.router_evidence', {'router': router})['evidence']


def review_fingerprint(owner: int, *, client=None) -> str:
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
    return str(_rust('router.watchdog.snapshot.review_fingerprint', {
        'routers': routers,
        'signals': list(FaultSignals(owner, client=client).iter_open()),
        'outbox': outbox,
        'channels': channels,
    })['fingerprint'])


__all__ = ['CHANNEL_SUPERVISORS', 'channel_health', 'health_snapshot', 'lead_lane', 'lead_router_entry',
           'needs_review', 'review_fingerprint']
