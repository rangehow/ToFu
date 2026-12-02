"""Watchdog fault signals: durable, idempotent records that wake the Watchdog (Rust cutover)."""
from __future__ import annotations

from collections.abc import Mapping
import time
import uuid

from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id
from lib.log import get_logger
from lib.storage.errors import StorageError

from ..contract import CONTRACT, NAMESPACES, validate

logger = get_logger(__name__)

SIGNALS = NAMESPACES['watchdogSignals']
OPEN_SIGNALS = NAMESPACES['watchdogOpenSignals']
TURN_FAULT_KINDS = frozenset(CONTRACT['$defs']['watchdogTurnErrorKind']['enum'])
UNHEALTHY_CHANNEL_STATES = frozenset(CONTRACT['$defs']['watchdogUnhealthyChannelState']['enum'])
_RESOLUTION_LIMIT = CONTRACT['$defs']['watchdogSignal']['properties']['resolution']['anyOf'][0]['maxLength']


def _now_ms() -> int:
    return int(time.time() * 1000)


def _conflict(error: BaseException) -> bool:
    return isinstance(error, StorageError) and error.code == 'database_conflict'


def _bounded(field: str, text) -> str:
    return str(_rust('router.watchdog.signals.bounded', {'field': field, 'text': text})['text'])


class FaultSignals:
    """One owner's signal records and their open index."""

    def __init__(self, owner: int, *, client=None, clock=None):
        self.owner = require_user_id(owner, context='watchdog signals')
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.clock = clock or _now_ms

    def signal_id(self, source: str, identity) -> str:
        return str(_rust('router.watchdog.signals.signal_id', {
            'owner': self.owner, 'source': source, 'identity': identity,
        })['signal_id'])

    def _key(self, signal_id: str) -> str:
        return f'{self.owner}:{signal_id}'

    def _read(self, namespace: str, key: str):
        row = self.client().query('record.get', {'namespace': namespace, 'key': key})
        if row is None:
            return None, 0
        value = row.get('value') if isinstance(row, Mapping) else None
        if not isinstance(value, Mapping):
            raise StorageError('database_integrity', 'Invalid watchdog signal record')
        return dict(value), int(row['version'])

    def _put(self, namespace: str, key: str, value: dict, expected_version: int) -> None:
        self.client(write=True).command('record.put', {
            'namespace': namespace, 'key': key, 'value': value, 'expected_version': expected_version,
        }, 'router-watchdog:' + uuid.uuid4().hex)

    def get(self, signal_id: str) -> dict | None:
        value, _ = self._read(SIGNALS, self._key(signal_id))
        if value is not None and (value.get('owner') != self.owner or value.get('signalId') != signal_id):
            raise StorageError('database_integrity', 'Watchdog signal escaped its owner')
        return value

    def record(self, source: str, identity, subject: dict, error: dict) -> tuple[dict, bool]:
        signal_id = self.signal_id(source, identity)
        signal, created = self.get(signal_id), False
        if signal is None:
            proposed = validate({
                'version': 1, 'owner': self.owner, 'signalId': signal_id, 'source': source,
                'state': 'open', 'subject': subject, 'error': error, 'createdAt': self.clock(),
                'resolvedAt': None, 'resolution': None}, 'watchdogSignal')
            try:
                self._put(SIGNALS, self._key(signal_id), proposed, 0)
                signal, created = proposed, True
            except StorageError as failure:
                if not _conflict(failure):
                    raise
                signal = self.get(signal_id)
                if signal is None:
                    raise
        if signal['state'] == 'open':
            self._index(signal)
        return signal, created

    def _index(self, signal: dict) -> None:
        key = self._key(signal['signalId'])
        if self._read(OPEN_SIGNALS, key)[0] is not None:
            return
        row = {'owner': self.owner, 'signalId': signal['signalId'], 'source': signal['source'],
               'conversationId': signal['subject'].get('conversationId', '')}
        try:
            self._put(OPEN_SIGNALS, key, row, 0)
        except StorageError as failure:
            if not _conflict(failure):
                raise

    def resolve(self, signal_ids: list[str], resolution: str) -> list[dict]:
        resolved = []
        for signal_id in signal_ids:
            key = self._key(signal_id)
            while True:
                value, version = self._read(SIGNALS, key)
                if value is None or value.get('owner') != self.owner:
                    raise ValueError(f'Unknown Watchdog signal {signal_id}')
                if value['state'] == 'resolved':
                    break
                updated = validate({**value, 'state': 'resolved', 'resolvedAt': self.clock(),
                                    'resolution': resolution}, 'watchdogSignal')
                try:
                    self._put(SIGNALS, key, updated, version)
                    value = updated
                    break
                except StorageError as failure:
                    if not _conflict(failure):
                        raise
            index, version = self._read(OPEN_SIGNALS, key)
            if index is not None:
                try:
                    self.client(write=True).command('record.delete', {
                        'namespace': OPEN_SIGNALS, 'key': key, 'expected_version': version,
                    }, 'router-watchdog:' + uuid.uuid4().hex)
                except StorageError as failure:
                    if not _conflict(failure):
                        raise
            resolved.append(value)
        return resolved

    def _index_page(self, after_id: str | None) -> tuple[list[dict], str | None]:
        from lib.project_dispatch.history import PAGE_ROWS
        prefix = f'{self.owner}:'
        rows = self.client().query('record.list', {
            'namespace': OPEN_SIGNALS, 'prefix': prefix,
            'after_key': prefix + after_id if after_id else '', 'limit': PAGE_ROWS + 1})
        if not isinstance(rows, list) or len(rows) > PAGE_ROWS + 1:
            raise StorageError('database_integrity', 'Invalid watchdog signal page')
        entries = []
        for row in rows[:PAGE_ROWS]:
            key = row.get('key') if isinstance(row, Mapping) else None
            value = row.get('value') if isinstance(row, Mapping) else None
            if (not isinstance(key, str) or not key.startswith(prefix) or not isinstance(value, Mapping)
                    or value.get('owner') != self.owner or value.get('signalId') != key[len(prefix):]):
                raise StorageError('database_integrity', 'Watchdog signal page escaped its owner')
            entries.append(dict(value))
        return entries, (entries[-1]['signalId'] if len(rows) > PAGE_ROWS else None)

    def _open(self, signal_id: str) -> dict | None:
        signal = self.get(signal_id)
        return signal if signal is not None and signal['state'] == 'open' else None

    def open_page(self, after_id: str | None = None) -> dict:
        entries, next_cursor = self._index_page(after_id)
        signals = [signal for signal in map(self._open, (entry['signalId'] for entry in entries))
                   if signal is not None]
        return {'signals': signals, 'next_cursor': next_cursor}

    def iter_open(self):
        cursor = None
        while True:
            entries, cursor = self._index_page(cursor)
            for entry in entries:
                signal = self._open(entry['signalId'])
                if signal is not None:
                    yield signal
            if cursor is None:
                return

    def open_turn_failures(self, conversation_id: str) -> list[dict]:
        failures, cursor = [], None
        while True:
            entries, cursor = self._index_page(cursor)
            for entry in entries:
                if entry.get('source') == 'turn' and entry.get('conversationId') == conversation_id:
                    signal = self._open(entry['signalId'])
                    if signal is not None:
                        failures.append(signal)
            if cursor is None:
                return failures


def render_signal_notice(signal: dict) -> str:
    return str(_rust('router.watchdog.signals.render_notice', {'signal': signal})['text'])


def wake_watchdog(owner: int, watchdog: dict, *, content: str, command_id: str, initiator: str,
                  origin: dict | None = None, dispatch=None) -> str:
    from lib.turn_initiation import stamp_initiator
    message = stamp_initiator({'role': 'user', 'content': content,
                               'origin': {'initiator': initiator, **(origin or {})}}, initiator)
    if dispatch is None:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
    return dispatch(watchdog['conversationId'], message, {}, user_id=owner, command_id=command_id,
                    log_prefix='[RouterWatchdog]', inject_mode='steer').disposition


def _available_watchdog(owner: int, client) -> dict | None:
    from .binding import router_watchdog
    binding = router_watchdog(owner, create=False, client=client)
    return binding if binding['availability'] == 'available' else None


def _review_will_wake(owner: int) -> bool:
    from .review import review_state
    return review_state(owner)['enabled']


def _record_and_wake(owner: int, watchdog: dict, *, source: str, identity, subject: dict, error: dict,
                     client, dispatch) -> dict:
    signals = FaultSignals(owner, client=client)
    signal, created = signals.record(source, identity, subject, error)
    if (created and subject.get('conversationId') != watchdog['conversationId']
            and not (signals.open_turn_failures(watchdog['conversationId']) and _review_will_wake(owner))):
        from lib.turn_initiation import INITIATOR_PEER
        origin = ({'sourceConversationId': subject['conversationId']}
                  if subject.get('conversationId') else {})
        disposition = wake_watchdog(owner, watchdog, content=render_signal_notice(signal),
                                    command_id='router-watchdog-signal:' + signal['signalId'],
                                    initiator=INITIATOR_PEER, origin=origin, dispatch=dispatch)
        if disposition not in ('started', 'steered', 'queued'):
            logger.warning('[RouterWatchdog] signal %s recorded; wake not accepted (%s)',
                           signal['signalId'], disposition)
    return signal


def _report(owner, source: str, build, *, client=None, dispatch=None) -> dict | None:
    try:
        owner = require_user_id(owner, context='watchdog fault report')
        watchdog = _available_watchdog(owner, client)
        if watchdog is None:
            return None
        built = build(owner, watchdog)
        if built is None:
            return None
        identity, subject, error = built[:3]
        return _record_and_wake(owner, watchdog, source=source, identity=identity, subject=subject,
                                error=error, client=client, dispatch=dispatch)
    except Exception:
        logger.warning('[RouterWatchdog] %s fault report failed owner=%s', source, owner, exc_info=True)
        return None


def _conversation_role(owner: int, conversation_id: str, watchdog: dict, client) -> tuple[str, str] | None:
    if conversation_id == watchdog['conversationId']:
        return 'watchdog', watchdog['projectPath']
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.conversations.project_identity import normalize_project_path
    from lib.conversations.repository import ConversationRepository
    from lib.router.home import is_router_home
    snapshot = ConversationRepository(client).get(conversation_id, user_id=owner, include_messages=False)
    settings = snapshot.metadata.get('settings') if snapshot is not None else None
    if not isinstance(settings, Mapping):
        return None
    project = normalize_project_path(settings.get('projectPath') or '')
    if settings.get('_coordinatorSource'):
        return 'worker', project
    if not project:
        return None
    bindings = (ProjectCoordinationRepository(owner) if client is None
                else ProjectCoordinationRepository(owner, client=client))
    if bindings.read(project)['conversationId'] != conversation_id:
        return None
    return ('global_router' if is_router_home(owner, project) else 'project_router'), project


def report_turn_failure(owner: int, *, conversation_id: str, turn_id: str, attempt_id: str,
                        error: Mapping | None, client=None, dispatch=None) -> dict | None:
    kind = error.get('kind') if isinstance(error, Mapping) else None
    if kind not in TURN_FAULT_KINDS or not conversation_id or not turn_id or not attempt_id:
        return None

    def build(owner, watchdog):
        role = _conversation_role(owner, conversation_id, watchdog, client)
        if role is None:
            return None
        res = _rust('router.watchdog.signals.build_turn_failure', {
            'conversation_id': conversation_id, 'turn_id': turn_id, 'attempt_id': attempt_id,
            'role': role[0], 'project': role[1], 'error': dict(error),
        })
        return None if res['skip'] else (res['identity'], res['subject'], res['error'])

    return _report(owner, 'turn', build, client=client, dispatch=dispatch)


def report_recovery_failure(owner: int, project: str, error: BaseException, *,
                            assignment: Mapping | None = None, episode=None,
                            client=None, dispatch=None) -> dict | None:
    if assignment is not None and isinstance(error, (PermissionError, ValueError)):
        return None

    def build(owner, watchdog):
        subject = {'role': 'dispatch', 'projectPath': project}
        identity = [project, '', type(error).__name__, str(getattr(error, 'code', '') or ''), episode]
        if assignment is not None:
            subject['assignmentId'] = str(assignment['id'])
            recipient = (assignment.get('request') or {}).get('recipientId')
            if recipient:
                subject['conversationId'] = recipient
            identity[1] = [str(assignment['id']), (assignment.get('grant') or {}).get('revision')]
        return identity, subject, {
            'kind': 'recovery_failed', 'detail': _bounded('detail', f'{type(error).__name__}: {error}')}

    return _report(owner, 'recovery', build, client=client, dispatch=dispatch)


def report_coordinator_wake_failure(owner: int, project: str, error: BaseException, *,
                                    conversation_id=None, source_attempt_id=None, wake=None,
                                    client=None, dispatch=None) -> dict | None:
    def build(owner, watchdog):
        from lib.router.home import is_router_home
        role = 'global_router' if is_router_home(owner, project) else 'project_router'
        subject = {'role': role, 'projectPath': project}
        if conversation_id:
            subject['conversationId'] = conversation_id
        identity = [conversation_id or '', source_attempt_id or '', wake or '',
                    type(error).__name__, str(getattr(error, 'code', '') or '')]
        detail = (f'Coordinator continuation could not start for request {source_attempt_id or "?"} '
                  f'(wake {wake or "?"}): {type(error).__name__}: {error}')
        error_view = {'kind': 'coordinator_wake_failed', 'detail': _bounded('detail', detail)}
        condition = {'kind': 'coordinator_wake', 'conversationId': conversation_id or '',
                     'projectPath': project, 'sinceMs': _now_ms()}
        episode = [conversation_id] if conversation_id else [project]
        return identity, subject, error_view, condition, episode

    source = ('coordination'
              if 'coordination' in CONTRACT['$defs']['watchdogSignal']['properties']['source']['enum']
              else 'recovery')
    return _report(owner, source, build, client=client, dispatch=dispatch)


def report_outbox_fault(owner: int, item, *, client=None, dispatch=None) -> dict | None:
    if item.state not in ('failed', 'unknown'):
        return None

    def build(owner, watchdog):
        res = _rust('router.watchdog.signals.build_outbox_fault', {
            'item_id': item.id, 'state': item.state, 'thread': item.thread,
            'error': item.error or '', 'error_detail': str(getattr(item, 'extra', {}).get('errorDetail') or ''),
        })
        return None if res['skip'] else (res['identity'], res['subject'], res['error'])

    return _report(owner, 'outbox', build, client=client, dispatch=dispatch)


def report_channel_status(owner: int, channel: str, account: Mapping | None, *,
                          client=None, dispatch=None) -> dict | None:
    status = (account or {}).get('status') or {}
    state = status.get('state') if isinstance(status, Mapping) else None
    if state not in UNHEALTHY_CHANNEL_STATES or not (account or {}).get('enabled'):
        return None

    def build(owner, watchdog):
        res = _rust('router.watchdog.signals.build_channel_status', {
            'channel': channel, 'account': dict(account or {}),
        })
        return None if res['skip'] else (res['identity'], res['subject'], res['error'])

    return _report(owner, 'channel', build, client=client, dispatch=dispatch)


def report_client_crash(owner: int, *, page_instance_id: str, kind: str, detail: str, hint: str = '',
                        client=None, dispatch=None) -> dict | None:
    if not page_instance_id:
        return None

    def build(owner, watchdog):
        return [page_instance_id], {'role': 'browser', 'pageInstanceId': page_instance_id}, {
            'kind': kind, 'detail': _bounded('detail', detail), 'hint': _bounded('hint', hint)}

    return _report(owner, 'client', build, client=client, dispatch=dispatch)


__all__ = ['FaultSignals', 'TURN_FAULT_KINDS', 'UNHEALTHY_CHANNEL_STATES', 'render_signal_notice',
           'report_channel_status', 'report_client_crash', 'report_coordinator_wake_failure',
           'report_outbox_fault', 'report_recovery_failure', 'report_turn_failure', 'wake_watchdog']
