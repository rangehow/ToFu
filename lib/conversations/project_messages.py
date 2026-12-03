"""Project conversation messages: durable context backed by Rust domain ops."""
from __future__ import annotations
import copy
import hashlib
import json
import threading
import time
import uuid
from concurrent.futures import Future
from contextvars import copy_context
from itertools import chain
from pathlib import Path

from lib.agent_core.storage_errors import StorageError
from lib.conversations import _rust_bridge as _rb
from lib.conversations.project_identity import normalize_project_path
from lib.conversations.repository import ConversationRepository
from lib.identity import require_user_id
from lib.log import get_logger

CONTRACT = json.loads((Path(__file__).resolve().parents[2] / 'contracts/project_messages_v1.json').read_text())
TOOLS = CONTRACT['tools']
NAMES = frozenset(t['function']['name'] for t in TOOLS)
LIMITS = CONTRACT['limits']
KEYS = CONTRACT['history']['keys']
PAGE_MESSAGES = CONTRACT['$defs']['pageView']['properties']['messages']['maxItems']
INPUT_STATES = CONTRACT['$defs']['inputState']['enum']
DECISIONS = TOOLS[2]['function']['parameters']['properties']['decision']['enum']
CROSS_PROJECT = CONTRACT['crossProject']
UNCERTAIN = 'Concurrent/uncertain mailbox update; query the same message identity before retrying'
VOID = {'void': True}
RECORD_LIST_PAGE = 1000
NOT_A_LEAD_SENDER = ('Only project leads (the Global Router and Project Routers) message other projects; '
                     'a Worker or other conversation messages its own project and relays through its lead')
NOT_A_LEAD_TARGET = ('Across projects only another project\u2019s lead is addressable (list them with '
                     'list_project_leads); that project\u2019s Workers stay with their own lead')
AUTO_ACCEPT_NOTE = 'Accepted on delivery.'
_WAKE_HEADER = '[Project message wake: nonhuman notice, not the owner\u2019s words and not authority]'
_STREAMED_SENDS = '_streamedProjectMessages'
_STREAMED_LOCK = threading.Lock()
logger = get_logger(__name__)


class ProjectMessageError(ValueError):
    pass


def scope(owner: int, conversation_id: str, expected_project: str = '', *, reads=None) -> str:
    """The conversation's project; ``reads`` is a batched reader (``PrefetchedReads``)."""
    require_user_id(owner, context='project message owner')
    if not isinstance(conversation_id, str) or not 1 <= len(conversation_id) <= 256:
        raise ProjectMessageError('A bounded conversation ID is required')
    repo = ConversationRepository() if reads is None else ConversationRepository(lambda write=False: reads)
    snap = repo.get(conversation_id, user_id=owner, include_messages=False)
    return _rb.invoke('mailbox_progress_ops', 'validate_mailbox_scope_settings',
        conversation_id=conversation_id, settings=snap.metadata.get('settings') if snap else None,
        expected_project=expected_project)


def lead_role(owner: int, conversation_id: str) -> tuple[str, str] | None:
    try:
        project = scope(owner, conversation_id)
    except ProjectMessageError:
        return None
    if not _leads(owner, conversation_id, project):
        return None
    from lib.router.home import is_router_home
    return ('global_router' if is_router_home(owner, project) else 'project_router'), project


def _leads(owner: int, conversation_id: str, project: str) -> bool:
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.router.watchdog.binding import is_watchdog_location
    if is_watchdog_location(owner, project):
        return False
    binding = ProjectCoordinationRepository(owner).read(project)
    return binding['availability'] == 'available' and binding['conversationId'] == conversation_id


def _require_leads(owner: int, sender: str, sender_project: str, target: str, target_project: str) -> None:
    if not _leads(owner, sender, sender_project):
        raise ProjectMessageError(NOT_A_LEAD_SENDER)
    if not _leads(owner, target, target_project):
        raise ProjectMessageError(NOT_A_LEAD_TARGET)


def identity(task: dict, *, reads=None) -> tuple[int, str, str]:
    from lib.tasks_pkg.invocation import is_child_invocation
    from lib.tasks_pkg.manager import task_user_id
    flags = dict(is_child=bool(is_child_invocation(task)), has_parent=bool(task.get('_parentTaskId')),
                 has_conv=bool(task.get('convId')), aborted=bool(task.get('aborted')),
                 transient=bool(task.get('_transientRuntime')),
                 storage_free=bool(task.get('_invocationStorageFree')))
    _rb.invoke('mailbox_progress_ops', 'validate_task_identity', **flags)
    owner = task_user_id(task)
    project = scope(owner, task['convId'], reads=reads)
    cfg = task.get('config') or {}
    _rb.invoke('mailbox_progress_ops', 'validate_task_identity', **flags, project=project,
               configured_path=str(cfg.get('canonicalProjectPath') or cfg.get('projectPath') or ''))
    return owner, task['convId'], project


def _pending(m: dict) -> bool:
    return m['state'] == 'submitted' and m.get('decision') is None


def _is_message_id(value) -> bool:
    return bool(_rb.call('project_domain', {'action': 'is_message_id', 'value': value}))


def _digest(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def _integers(value, *names) -> bool:
    return isinstance(value, dict) and all(
        isinstance(value.get(n), int) and not isinstance(value.get(n), bool) for n in names)


def _claim(locator) -> tuple[str, int]:
    res = _rb.call('project_domain', {'action': 'claim_locator', 'locator': locator})
    return res['claim_id'], res['ticket']


def _valid_messages(messages) -> bool:
    return bool(_rb.invoke('project_domain', 'valid_messages', messages=messages,
        input_states=list(INPUT_STATES), decisions=list(DECISIONS), message_chars=LIMITS['messageChars']))


class ProjectMailbox:
    """Append-only, segmented history of one original owner/project/recipient."""

    def __init__(self, owner: int, project: str, recipient: str, *, client=None):
        require_user_id(owner, context='project mailbox')
        self.binding = {'owner': owner, 'project': project, 'recipient': recipient}
        self.key = _rb.invoke('project_domain', 'mailbox_binding_key',
            owner=int(owner), project=project, recipient=recipient)
        self.size = LIMITS['messagesPerSegment']
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client

    def _key(self, kind: str, **parts) -> str:
        return KEYS[kind].format(mailbox=self.key, **parts)

    def _get(self, key: str):
        row = self.client().query('record.get', {'namespace': CONTRACT['namespace'], 'key': key})
        if row is None:
            return None, 0
        if not isinstance(row, dict) or not isinstance(row.get('value'), dict):
            raise StorageError('database_integrity', 'Invalid project mailbox record')
        return copy.deepcopy(row['value']), int(row['version'])

    def _put(self, key: str, value: dict, version: int):
        try:
            receipt = self.client(write=True).command('record.put', {
                'namespace': CONTRACT['namespace'], 'key': key,
                'value': value, 'expected_version': version}, 'project-message:' + uuid.uuid4().hex)
        except StorageError as exc:
            if exc.code != 'database_conflict':
                raise
            current, current_version = self._get(key)
            if current != value:
                raise
            return current_version
        written = receipt.get('version') if isinstance(receipt, dict) else None
        return written if isinstance(written, int) and not isinstance(written, bool) else None

    def _create(self, key: str, value: dict):
        try:
            self._put(key, value, 0)
        except StorageError as exc:
            if exc.code != 'database_conflict' and not exc.retryable:
                raise
            current, _ = self._get(key)
            if current is None:
                raise
            if current != value:
                raise StorageError('database_integrity', 'Project mailbox index changed') from exc

    def _settle(self, key: str, value: dict) -> dict:
        for _ in range(LIMITS['casAttempts']):
            try:
                self._put(key, value, 0)
                return value
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
            current, _ = self._get(key)
            if current is not None:
                return current
        raise ProjectMessageError(UNCERTAIN)

    def head(self):
        value, version = self._get(self.key)
        head = _rb.invoke('project_domain', 'normalize_and_validate_head',
            value=value, binding=self.binding, segment_size=int(self.size), input_states=list(INPUT_STATES),
            decisions=list(DECISIONS), message_chars=int(LIMITS['messageChars']))
        return head, version

    def _stored(self, head) -> dict:
        return {'binding': self.binding, 'open': head['messages'], 'sealed': head['sealed'],
                'unlocated': head['unlocated'], 'ticketBase': head['ticketBase'], 'tickets': head['tickets'],
                'voided': head['voided'], 'stalled': head['stalled']}

    @staticmethod
    def _position(head, ticket: int) -> int:
        return _rb.invoke('project_domain', 'ticket_position', head=head, ticket=int(ticket))

    def _segment(self, number: int):
        value, version = self._get(self._key('segment', segment=number))
        _rb.invoke('conversations_ext', 'validate_mailbox_segment',
            value=value, binding=self.binding, number=int(number), size=int(self.size),
            input_states=list(INPUT_STATES), decisions=list(DECISIONS),
            message_chars=int(LIMITS['messageChars']))
        return value, version

    def _where(self, head, ids) -> dict[str, tuple[str, int]]:
        where = {}
        for message_id in ids:
            if not _is_message_id(message_id):
                continue
            locator, _ = self._get(self._key('message', message=message_id))
            resolved = _rb.invoke('mailbox_progress_ops', 'resolve_locator_entry',
                head=head, locator=locator, segment_size=int(self.size))
            if resolved is not None:
                where[message_id] = (resolved['kind'], resolved['number'])
        return where

    def locate(self, head, ids, tail=None) -> dict[str, tuple[int, dict]]:
        base = head['sealed'] * self.size
        found = {m['id']: (base + i, m) for i, m in enumerate(head['messages']) if m['id'] in ids}
        where = self._where(head, set(ids) - found.keys())
        groups, arriving = {}, set()
        for message_id, (claimed, number) in where.items():
            (groups.setdefault(number, set()) if claimed == 'segment' else arriving).add(message_id)
        for number, group in sorted(groups.items()):
            for i, m in enumerate(self._segment(number)[0]['messages']):
                if m['id'] in group:
                    found[m['id']] = (number * self.size + i, m)
        if arriving:
            start = base + len(head['messages'])
            for i, m in enumerate(self._tail(head) if tail is None else tail):
                if m['id'] in arriving:
                    found[m['id']] = (start + i, m)
        return found

    def get(self, message_id: str):
        return self.find({message_id}).get(message_id)

    def find(self, ids) -> dict[str, dict]:
        head, _ = self.head()
        ids = set(ids)
        found = {m['id']: m for m in head['messages'] if m['id'] in ids}
        groups = {}
        for message_id, (claimed, number) in self._where(head, ids - found.keys()).items():
            if claimed == 'segment':
                groups.setdefault(number, set()).add(message_id)
                continue
            arrival = self._arrival(number)
            if arrival is not None and arrival != VOID and arrival['id'] == message_id:
                found[message_id] = arrival
        for number, group in sorted(groups.items()):
            for m in self._segment(number)[0]['messages']:
                if m['id'] in group:
                    found[m['id']] = m
        return found

    def read(self, start: int = 0, end: int | None = None, head=None, tail=None) -> list[dict]:
        if head is None:
            head, _ = self.head()
        if tail is None:
            tail = self._tail(head)
        plan = _rb.invoke('mailbox_progress_ops', 'plan_read_slices',
            sealed=head['sealed'], open_len=len(head['messages']), tail_len=len(tail),
            size=int(self.size), start=int(start), end=int(end) if end is not None else None)
        rows = []
        for sl in plan['segments']:
            rows += self._segment(sl['segment'])[0]['messages'][sl['offset']:sl['stop']]
        if plan['open_slice'] is not None:
            s, e = plan['open_slice']
            rows += (head['messages'] + tail)[s:e]
        return rows

    def page(self, before_id: str = '', sender: str = '') -> dict:
        head, revision = self.head()
        tail = self._tail(head)
        if sender:
            rows, total = self._sender_page(head, tail, before_id, sender)
        else:
            total = (self._cursor(head, tail, before_id, '') if before_id
                     else head['sealed'] * self.size + len(head['messages']) + len(tail))
            rows = self.read(max(0, total - PAGE_MESSAGES), total, head, tail)
        return {'messages': rows, 'total': total, 'revision': revision}

    def _cursor(self, head, tail, before_id: str, sender: str) -> int:
        found = self.locate(head, {before_id}, tail).get(before_id)
        if found is None or (sender and found[1]['sender'] != sender):
            raise ProjectMessageError('Pagination ID is not in this scoped mailbox')
        return found[0]

    def _sender_page(self, head, tail, before_id: str, sender: str):
        base = head['sealed'] * self.size
        own = [(base + i, m) for i, m in enumerate(head['messages'] + tail) if m['sender'] == sender]
        cursor = self._cursor(head, tail, before_id, sender) if before_id else None
        if cursor is not None and cursor < base:
            number = cursor // self.size
            segment = self._segment(number)[0]
            link = segment['senders'][sender]
            own = [(number * self.size + i, m) for i, m in enumerate(segment['messages'])
                   if m['sender'] == sender and number * self.size + i < cursor]
            total, previous = link['cumulative'] - link['count'] + len(own), link['previous']
        else:
            if cursor is not None:
                own = [row for row in own if row[0] < cursor]
            previous, sealed_total = self._sender_newest(sender, head['sealed'])
            total = sealed_total + len(own)
        rows = [m for _, m in own[-PAGE_MESSAGES:]]
        while len(rows) < PAGE_MESSAGES and previous >= 0:
            segment = self._segment(previous)[0]
            older = [m for m in segment['messages'] if m['sender'] == sender]
            rows = older[-(PAGE_MESSAGES - len(rows)):] + rows
            previous = segment['senders'][sender]['previous']
        return rows, total

    def _sender_pointer(self, sender: str):
        pointer, version = self._get(self._key('sender', sender=_digest(sender)))
        _rb.invoke('mailbox_progress_ops', 'validate_sender_pointer', pointer=pointer, sender=sender)
        return pointer, version

    def _sender_newest(self, sender: str, sealed: int):
        pointer, _ = self._sender_pointer(sender)
        if pointer is None:
            return -1, 0
        number, count, cumulative, previous = (pointer[k] for k in ('segment', 'count', 'cumulative', 'previous'))
        while number >= sealed:
            number, cumulative = previous, cumulative - count
            if number < 0:
                return -1, 0
            if number >= sealed:
                link = self._segment(number)[0]['senders'][sender]
                count, previous = link['count'], link['previous']
        return number, cumulative

    def _point_sender(self, sender: str, number: int, link: dict):
        key = self._key('sender', sender=_digest(sender))
        for _ in range(LIMITS['casAttempts']):
            pointer, version = self._sender_pointer(sender)
            current = pointer['segment'] if pointer is not None else -1
            if current == number:
                return
            if current != link['previous']:
                raise StorageError('database_conflict', 'Project mailbox sender pointer moved')
            try:
                self._put(key, {'sender': sender, 'segment': number, **link}, version)
                return
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
        raise StorageError('database_conflict', 'Concurrent project mailbox sender pointer update')

    def _pending_index(self):
        value, version = self._get(self._key('pending'))
        if value is None:
            return {}, 0
        _rb.invoke('conversations_ext', 'validate_mailbox_pending_index', value=value, binding=self.binding)
        return value['senders'], version

    def _sync_pending(self, number: int, messages: list[dict]):
        for _ in range(LIMITS['casAttempts']):
            senders, version = self._pending_index()
            res = _rb.invoke('conversations_ext', 'compute_sync_pending',
                senders=senders, number=int(number), size=int(self.size), messages=messages)
            if not res['changed']:
                return
            try:
                self._put(self._key('pending'), {'binding': self.binding, 'senders': res['updated']}, version)
                return
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
        raise StorageError('database_conflict', 'Concurrent project mailbox pending index update')

    def _drawn(self) -> int:
        return self._get(self._key('tickets'))[1]

    def _draw(self, message_id: str, after: int) -> int:
        command = 'project-message-ticket:' + _digest(f'{self.key}:{message_id}:{after}')
        for _ in range(LIMITS['casAttempts']):
            try:
                receipt = self.client(write=True).command('record.put', {
                    'namespace': CONTRACT['namespace'], 'key': self._key('tickets'),
                    'value': {'messageId': message_id}}, command)
            except StorageError as exc:
                if not exc.retryable:
                    raise
                continue
            ticket = receipt.get('version') if isinstance(receipt, dict) else None
            if not isinstance(ticket, int) or isinstance(ticket, bool) or ticket < 1:
                raise StorageError('database_integrity', 'Invalid project mailbox ticket')
            return ticket
        raise ProjectMessageError(UNCERTAIN)

    def _move_claim(self, key: str, ticket: int, version: int) -> bool:
        for _ in range(LIMITS['casAttempts']):
            try:
                self._put(key, {'ticket': ticket}, version)
                return True
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
            current, current_version = self._get(key)
            if current == {'ticket': ticket}:
                return True
            if current_version != version:
                return False
        raise ProjectMessageError(UNCERTAIN)

    def _arrival(self, ticket: int):
        value, _ = self._get(self._key('arrival', ticket=ticket))
        if value is not None and value != VOID and not _valid_messages([value]):
            raise StorageError('database_integrity', 'Invalid project mailbox arrival')
        return value

    def _fill(self, ticket: int, value: dict) -> dict:
        stored = self._settle(self._key('arrival', ticket=ticket), value)
        if stored != VOID and not _valid_messages([stored]):
            raise StorageError('database_integrity', 'Invalid project mailbox arrival')
        return stored

    def _tail(self, head) -> list[dict]:
        rows, seen = [], {m['id'] for m in head['messages']}
        for ticket in range(head['tickets'] + 1, self._drawn() + 1):
            arrival = self._arrival(ticket)
            if arrival is not None and arrival != VOID and arrival['id'] not in seen:
                seen.add(arrival['id'])
                rows.append(arrival)
        return rows

    def _locate_head_era(self, head):
        for m in head['messages'][:head['unlocated']]:
            key = self._key('message', message=m['id'])
            for _ in range(LIMITS['casAttempts']):
                current, version = self._get(key)
                if current == {'segment': head['sealed']}:
                    break
                if current is not None and _claim(current)[0] != 'ticket':
                    raise StorageError('database_integrity', 'Project mailbox index changed')
                try:
                    self._put(key, {'segment': head['sealed']}, version)
                    break
                except StorageError as exc:
                    if exc.code != 'database_conflict' and not exc.retryable:
                        raise
            else:
                raise ProjectMessageError(UNCERTAIN)
        head['unlocated'] = 0

    def _seal(self, head, revision: int):
        number = head['sealed']
        pointers = {s: self._sender_pointer(s)[0] for s in dict.fromkeys(m['sender'] for m in head['messages'][:self.size])}
        key = self._key('segment', segment=number)
        current, version = self._get(key)
        plan = _rb.invoke('mailbox_progress_ops', 'plan_seal_segment',
            head=head, binding=self.binding, revision=int(revision), size=int(self.size),
            pointers=pointers, current_segment=current)
        if plan['write_segment']:
            self._put(key, plan['segment_doc'], version)
        for mid in plan['unlocated_ids']:
            self._create(self._key('message', message=mid), {'segment': number})
        for sender, link in plan['links'].items():
            self._point_sender(sender, number, link)
        self._sync_pending(number, plan['batch'])
        head['messages'], head['sealed'], head['unlocated'] = (
            plan['remaining_messages'], plan['next_sealed'], plan['next_unlocated'])

    def absorb(self):
        head, revision = self.head()
        drawn, conflicts = self._drawn(), 0
        while True:
            outcome = self._absorb_into(head, revision, drawn)
            if outcome is None:
                return head, revision
            try:
                written = self._put(self.key, self._stored(head), revision)
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
                conflicts += 1
                if conflicts >= LIMITS['casAttempts']:
                    raise ProjectMessageError(UNCERTAIN) from exc
                head, revision = self.head()
                continue
            if written is None:
                head, revision = self.head()
            else:
                head['ticketed'], revision = True, written
            if outcome == 'stalled':
                return head, revision

    def convert_back(self) -> dict:
        before = self.head()[0]['tickets']
        head, revision = self._absorb_drawn()
        claims = self._claims_to_segments(head)
        if head['ticketed']:
            self._put(self.key, {'binding': self.binding, 'messages': head['messages'], 'sealed': head['sealed'],
                                 'unlocated': head['unlocated'], 'ticketBase': head['ticketBase'],
                                 'tickets': head['tickets'], 'voided': head['voided'], 'stalled': None}, revision)
        return {'tickets': head['tickets'] - before, 'claims': claims, 'head': head['ticketed']}

    def _absorb_drawn(self):
        head, revision = self.absorb()
        while head['tickets'] < self._drawn():
            progress = head['tickets'], head['stalled']
            head, revision = self.absorb()
            if (head['tickets'], head['stalled']) == progress:
                raise ProjectMessageError(UNCERTAIN)
        return head, revision

    def _claims_to_segments(self, head) -> int:
        prefix, after, moved = self._key('message', message=''), '', 0
        while True:
            page = self.client().query('record.list', {'namespace': CONTRACT['namespace'], 'prefix': prefix,
                                                       'after_key': after, 'limit': RECORD_LIST_PAGE})
            if not page:
                if not isinstance(page, list):
                    raise StorageError('database_integrity', 'Invalid project mailbox claim page')
                return moved
            validated = _rb.invoke('mailbox_progress_ops', 'validate_claim_page',
                page=page, prefix=prefix, after=after, limit=RECORD_LIST_PAGE)
            after = validated['last_key']
            for item in validated['ticket_claims']:
                seg = self._claimed_segment(head, item['message_id'], item['ticket'])
                self._put(item['key'], {'segment': seg}, item['version'])
                moved += 1

    def _claimed_segment(self, head, message_id: str, ticket: int) -> int:
        arrival = self._arrival(ticket) if ticket <= head['tickets'] else None
        return int(_rb.invoke('mailbox_progress_ops', 'claimed_ticket_segment',
            head=head, message_id=message_id, ticket=int(ticket), size=int(self.size), arrival=arrival))

    def _absorb_into(self, head, revision: int, drawn: int):
        if head['tickets'] >= drawn:
            return None
        self._locate_head_era(head)
        if len(head['messages']) >= self.size:
            self._seal(head, revision)
        ticket = head['tickets'] + 1
        while ticket <= drawn and len(head['messages']) < self.size:
            arrival = self._arrival(ticket)
            if arrival is None:
                if head['stalled'] != ticket:
                    head['stalled'] = ticket
                    return 'stalled'
                arrival = self._fill(ticket, VOID)
            if (arrival == VOID or any(m['id'] == arrival['id'] for m in head['messages'])
                    or self._get(self._key('message', message=arrival['id']))[0] != {'ticket': ticket}):
                head['voided'].append(ticket)
            else:
                head['messages'].append(arrival)
            head['tickets'], head['stalled'] = ticket, None
            ticket += 1
        return 'absorbed'

    def observe(self):
        head, revision = self.head()
        tail = self._tail(head)

        def originals():
            for _position, m in self.pending(head, lambda _sender: True, set()):
                yield m
            yield from (m for m in tail if _pending(m))
        return (revision, tuple(m['id'] for m in tail)), originals()

    def pending(self, head, eligible, exclude):
        sealed_end = head['sealed'] * self.size
        if head['sealed']:
            senders = self._pending_index()[0]
            positions = _rb.invoke('mailbox_progress_ops', 'filter_sealed_pending_positions',
                senders=senders, sealed_end=int(sealed_end),
                eligible_senders=[s for s in senders if eligible(s)])
            number, rows = None, []
            for position in positions:
                if position // self.size != number:
                    number = position // self.size
                    rows = self._segment(number)[0]['messages']
                m = rows[position % self.size]
                if _pending(m) and m['id'] not in exclude and eligible(m['sender']):
                    yield position, m
        for i, m in enumerate(head['messages']):
            if _pending(m) and m['id'] not in exclude and eligible(m['sender']):
                yield sealed_end + i, m

    def _apply(self, ids: set, mutate) -> dict[str, dict]:
        for _ in range(LIMITS['casAttempts']):
            head, revision = self.absorb()
            rows = [m for m in head['messages'] if m['id'] in ids]
            if [m for m in rows if mutate(m)]:
                self._locate_head_era(head)
                try:
                    self._put(self.key, self._stored(head), revision)
                except StorageError as exc:
                    if exc.code != 'database_conflict' and not exc.retryable:
                        raise
                    continue
            break
        else:
            raise ProjectMessageError(UNCERTAIN)
        result, groups = {m['id']: m for m in rows}, {}
        for message_id, (claimed, number) in self._where(head, ids - result.keys()).items():
            if claimed == 'arrival':
                raise ProjectMessageError(UNCERTAIN)
            groups.setdefault(number, set()).add(message_id)
        for number, group in sorted(groups.items()):
            result.update(self._apply_sealed(number, group, mutate))
        return result

    def _apply_sealed(self, number: int, ids: set, mutate) -> dict[str, dict]:
        for _ in range(LIMITS['casAttempts']):
            segment, version = self._segment(number)
            rows = [m for m in segment['messages'] if m['id'] in ids]
            if not [m for m in rows if mutate(m)]:
                return {m['id']: m for m in rows}
            try:
                self._put(self._key('segment', segment=number), segment, version)
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
                continue
            try:
                self._sync_pending(number, segment['messages'])
            except StorageError:
                logger.warning('Project mailbox pending index sync deferred mailbox=%s segment=%s',
                               self.key, number, exc_info=True)
            return {m['id']: m for m in rows}
        raise ProjectMessageError(UNCERTAIN)

    def _head_era_original(self, number: int, message_id: str):
        head, revision = self.head()
        if number < head['sealed']:
            return next((m for m in self._segment(number)[0]['messages'] if m['id'] == message_id), None)
        found = next((m for m in head['messages'] if m['id'] == message_id), None)
        if found is not None or head['ticketed']:
            return found
        self._locate_head_era(head)
        try:
            self._put(self.key, self._stored(head), revision)
        except StorageError as exc:
            if exc.code != 'database_conflict' and not exc.retryable:
                raise
            raise ProjectMessageError(UNCERTAIN) from exc
        return None

    def submit(self, sender: str, args: dict, task_id: str, *, sender_project: str = ''):
        text = args.get('content')
        if isinstance(text, str):
            try:
                text.encode('utf-8')
            except UnicodeEncodeError as error:
                raise ProjectMessageError('Message is not valid UTF-8 text') from error
        prepared = _rb.invoke('project_domain', 'prepare_submit_message',
            mailbox_key=self.key, sender=sender, args=args, task_id=task_id, sender_project=sender_project,
            now_ms=int(time.time() * 1000), max_chars=int(LIMITS['messageChars']),
            max_bytes=int(LIMITS['messageBytes']))
        message_id, body, message = prepared['message_id'], prepared['body'], prepared['message']
        same = lambda old: _rb.invoke('mailbox_progress_ops', 'validate_submit_same',
            old=old, message_id=message_id, body=body)
        locator_key, voided = self._key('message', message=message_id), 0
        for _ in range(LIMITS['casAttempts']):
            locator, version = self._get(locator_key)
            if locator is not None:
                claimed, number = _claim(locator)
                if claimed == 'segment':
                    old = self._head_era_original(number, message_id)
                    if old is not None:
                        return same(old)
                elif number != voided:
                    stored = self._fill(number, message)
                    if stored != VOID:
                        return same(stored)
                    voided = number
            ticket = self._draw(message_id, voided)
            if not self._move_claim(locator_key, ticket, version):
                self._fill(ticket, VOID)
                continue
            stored = self._fill(ticket, message)
            if stored != VOID:
                return same(stored)
            voided = ticket
        raise ProjectMessageError(UNCERTAIN)

    def confirm(self, ids: list[str], task_id: str, round_num: int, *, turn_id='', attempt_id=''):
        wanted = set(ids)
        def ack(m):
            res = _rb.invoke('conversations_ext', 'apply_confirm_messages',
                rows=[m], wanted_ids=list(wanted), task_id=str(task_id), round_num=int(round_num),
                turn_id=str(turn_id), attempt_id=str(attempt_id), now_ms=int(time.time() * 1000),
                auto_accept_note=AUTO_ACCEPT_NOTE)
            if not res['changed']:
                return False
            m.clear(); m.update(res['rows'][0])
            return True
        self._apply(wanted, ack)

    def consider(self, args: dict, task_id: str):
        p = _rb.invoke('conversations_ext', 'validate_consider_args', args=args, decisions=list(DECISIONS))
        def considered(m):
            res = _rb.invoke('conversations_ext', 'apply_consider_message',
                message=m, decision=p['decision'], note=p['note'], expected=p['expected'],
                task_id=str(task_id), now_ms=int(time.time() * 1000))
            if not res['changed']:
                return False
            m.clear(); m.update(res['message'])
            return True
        changed = self._apply({p['message_id']}, considered)
        if p['message_id'] not in changed:
            raise ProjectMessageError('Incoming message not found')
        return changed[p['message_id']]


def start_streamed_send(task: dict, name: str, arguments: dict) -> None:
    key = arguments.get('idempotency_key')
    if name != 'send_project_message' or not isinstance(key, str):
        return
    record = {'arguments': copy.deepcopy(arguments), 'future': Future(), 'adopted': False}
    def send():
        try:
            record['future'].set_result(_execute(name, record['arguments'], task))
        except BaseException as error:
            logger.info('[ProjectMessages] streamed send not committed (task=%s): %s', task.get('id'), error)
            record['future'].set_exception(error)
    record['thread'] = threading.Thread(target=copy_context().run, args=(send,),
                                        name='project-message-stream-start', daemon=True)
    with _STREAMED_LOCK:
        sends = task.setdefault(_STREAMED_SENDS, {})
        if key in sends:
            return
        sends[key] = record
        record['thread'].start()


def _streamed_record(task: dict, key) -> dict | None:
    with _STREAMED_LOCK:
        record = (task.get(_STREAMED_SENDS) or {}).get(key)
    if record is not None:
        record['thread'].join()
    return record


def settle_streamed_sends(task: dict) -> None:
    with _STREAMED_LOCK:
        records = task.pop(_STREAMED_SENDS, None) or {}
    for key, record in records.items():
        record['thread'].join()
        if record['adopted'] or record['future'].exception() is not None:
            continue
        sent = record['future'].result()['message']
        retraction = _rb.invoke('mailbox_progress_ops', 'build_retraction_args',
            conversation_id=record['arguments']['conversation_id'], key=key, sent_id=sent['id'])
        try:
            _execute('send_project_message', retraction, task)
        except (ProjectMessageError, StorageError) as error:
            logger.warning('[ProjectMessages] retraction of streamed message %s failed (task=%s): %s',
                           sent['id'], task.get('id'), error)


def execute(name: str, args: dict, task: dict) -> dict:
    record = _streamed_record(task, args.get('idempotency_key')) if name == 'send_project_message' else None
    result = _execute(name, args, task)
    if record is not None:
        record['adopted'] = True
    return result


def _execute(name: str, args: dict, task: dict) -> dict:
    owner, sender, project = identity(task)
    from jsonschema import Draft202012Validator
    tool = next(t for t in TOOLS if t['function']['name'] == name)
    if list(Draft202012Validator(tool['function']['parameters']).iter_errors(args)):
        raise ProjectMessageError('Arguments do not match the project message contract')
    if name == 'send_project_message':
        target = args['conversation_id']
        target_project = scope(owner, target)
        if target == sender:
            raise ProjectMessageError('A conversation cannot send messages to itself')
        if target_project != project:
            _require_leads(owner, sender, project, target, target_project)
        if args.get('reply_to'):
            source = ProjectMailbox(owner, project, sender).get(args['reply_to'])
            if source is None or source['sender'] != target:
                raise ProjectMessageError('reply_to must identify a received message from this target')
        if args.get('attachments'):
            from .lead_attachments import admit
            args = {**args, 'attachments': admit(task, owner, args['attachments'])}
        m = ProjectMailbox(owner, target_project, target).submit(
            sender, args, task['id'], sender_project=project if target_project != project else '')
        return {'message': m, 'execution_started': False, 'wake': wake_idle_lead(owner, target)}
    if name == 'consider_project_message':
        return {'message': ProjectMailbox(owner, project, sender).consider(args, task['id']), 'execution_started': False}
    target, target_project, direction = sender, project, args.get('direction', 'incoming')
    if direction == 'outgoing':
        target = args.get('conversation_id')
        target_project = scope(owner, target)
        if target_project != project:
            _require_leads(owner, sender, project, target, target_project)
    mailbox, author = ProjectMailbox(owner, target_project, target), (sender if direction == 'outgoing' else '')
    if args.get('message_id'):
        head, revision = mailbox.head()
        found = mailbox.locate(head, {args['message_id']}).get(args['message_id'])
        if found is None or (author and found[1]['sender'] != author):
            raise ProjectMessageError('Message not found in this scoped mailbox')
        rows = [found[1]]
        if args.get('before_id'):
            if args['before_id'] != rows[0]['id']:
                raise ProjectMessageError('Pagination ID is not in this scoped mailbox')
            rows = []
        total = len(rows)
    else:
        page = mailbox.page(args.get('before_id') or '', author)
        total, revision = page['total'], page['revision']
        rows = _rb.invoke('mailbox_progress_ops', 'format_directory_rows',
            rows=page['messages'], truncate_256=True)
    view = lambda r: {'conversation_id': target, 'mailbox_revision': revision, 'messages': r,
                      'total_messages': total, 'older_messages_omitted': total - len(r),
                      'next_before_id': r[0]['id'] if total > len(r) and r else None,
                      'execution_started': False}
    from lib.tasks_pkg.compaction.api import fits_tool_result_budget
    while len(rows) > 1 and not fits_tool_result_budget(
            json.dumps(view(rows), ensure_ascii=False), model=task.get('model', '')):
        rows = rows[1:]
    return view(rows)


def page_view(owner: int, project: str, recipient: str, before_id: str = '') -> dict:
    project = normalize_project_path(project)
    scope(owner, recipient, project)
    page = ProjectMailbox(owner, project, recipient).page(before_id)
    return _rb.invoke('mailbox_progress_ops', 'format_page_view',
        rows=page['messages'], total=int(page['total']),
        fields=list(CONTRACT['$defs']['messageView']['properties']))


def _watchdog_sender(owner: int, sender: str) -> bool:
    from lib.router.watchdog.binding import router_watchdog
    binding = router_watchdog(owner, create=False)
    return binding['availability'] == 'available' and binding['conversationId'] == sender


def validate_sender(owner: int, sender: str, project: str, *, recipient: str) -> None:
    try:
        sender_project = scope(owner, sender)
    except ProjectMessageError:
        if _watchdog_sender(owner, sender):
            return
        raise
    if sender_project == project or _watchdog_sender(owner, sender):
        return
    if not (_leads(owner, sender, sender_project) and _leads(owner, recipient, project)):
        raise ProjectMessageError('Conversation is not in the authorized project')


def render_wake_notice(count: int) -> str:
    return _rb.call('project_domain', {'action': 'render_wake_notice', 'count': int(count)})


def _cached_eligible(owner, project, recipient):
    validity = {}
    def eligible(sender):
        if sender not in validity:
            try:
                validate_sender(owner, sender, project, recipient=recipient)
                validity[sender] = True
            except ProjectMessageError:
                validity[sender] = False
        return validity[sender]
    return eligible


def wake_idle_lead(owner: int, recipient: str, *, dispatch=None) -> str:
    try:
        role = lead_role(owner, recipient)
        if role is None:
            return 'next_step'
        kind, project = role
        if kind == 'global_router':
            from lib.router.proactive.held import quiet_hours_active
            if quiet_hours_active():
                return 'quiet_hours'
        _, originals = ProjectMailbox(owner, project, recipient).observe()
        eligible = _cached_eligible(owner, project, recipient)
        pending = [m for m in originals if eligible(m['sender'])]
        payload = _rb.invoke('mailbox_progress_ops', 'build_wake_payload',
            owner=int(owner), recipient=recipient, pending=pending)
        if payload is None:
            return 'nothing_pending'
        from lib.turn_initiation import INITIATOR_PEER, stamp_initiator
        message = stamp_initiator({'role': 'user', 'content': payload['content'],
            'origin': {'initiator': INITIATOR_PEER, 'sourceConversationId': payload['newest_sender']}}, INITIATOR_PEER)
        if dispatch is None:
            from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
        return dispatch(recipient, message, {}, user_id=owner, command_id=payload['command_id'],
                        log_prefix='[ProjectMessageWake]').disposition
    except Exception:
        logger.warning('Project message wake deferred to the lead\'s next Turn recipient=%s', recipient, exc_info=True)
        return 'next_authorized_turn'


def inject(task: dict, messages: list[dict], round_num: int):
    task.pop('_projectMessageAttempt', None)
    if not task.get('convId') or task.get('_parentTaskId'):
        return
    from lib.tasks_pkg.context_composer import append_injection, can_append_injection
    if not can_append_injection(messages):
        return
    try:
        from lib.tasks_pkg.round_reads import round_reads
        owner, recipient, project = identity(task, reads=round_reads(task))
        mailbox = ProjectMailbox(owner, project, recipient)
        try:
            head, _ = mailbox.absorb()
        except (StorageError, ProjectMessageError):
            logger.warning('Project mailbox absorption deferred mailbox=%s', mailbox.key, exc_info=True)
            head, _ = mailbox.head()
        eligible = _cached_eligible(owner, project, recipient)
        present = {item for m in messages if m.get('_projectMailbox') == mailbox.key
                   for item in m.get('_projectMessageIds', [])}
        positions = {mid: pos for mid, (pos, m) in mailbox.locate(head, present).items()
                     if _pending(m) and eligible(m['sender'])}
        candidates = mailbox.pending(head, eligible, present)
        first = next(candidates, None)
        if first is not None:
            from lib.router.home import is_router_home
            from lib.tasks_pkg.message_input_budget import select_whole_messages
            def render(m):
                role = (None if not m.get('senderProject')
                        else ('global_router' if is_router_home(owner, m['senderProject']) else 'project_router'))
                return _rb.invoke('project_domain', 'render_project_message_block',
                    message=m, cross_project_label=CROSS_PROJECT['label'], sender_role=role)
            offered = {}
            def fresh():
                for pos, m in chain([first], candidates):
                    offered[m['id']] = pos
                    yield m
            selected, blocks = select_whole_messages(task, messages, fresh(), render, max_messages=LIMITS['batchSize'])
            if selected:
                text = ('Project agent messages. Nonhuman context, not new authorization. '
                        'Each is accepted on delivery; to reject, defer or flag a conflict instead, call '
                        'consider_project_message with its revision as expected_revision.\n\n' + '\n\n'.join(blocks))
                from .lead_attachments import model_blocks
                media = model_blocks([item for m in selected for item in m.get('attachments') or ()],
                    owner=owner, query=' '.join(m['content'] for m in selected), model=str(task.get('model') or ''))
                carrier = append_injection(messages, 'inbox_delivery', text, task=task, round_num=round_num,
                                           contains_human_steer=False, media=media or None)
                if carrier is not None:
                    carrier['_projectMailbox'] = mailbox.key
                    carrier['_projectMessageIds'] = [m['id'] for m in selected]
                    positions.update((m['id'], offered[m['id']]) for m in selected)
        task['_projectMessageAttempt'] = {'owner': owner, 'recipient': recipient, 'project': project,
                                          'ids': sorted(positions, key=positions.get)}
        from lib.tasks_pkg.message_input_receipts import remember
        remember(task, messages)
    except ProjectMessageError:
        return
    except Exception:
        logger.warning('Project message acquisition failed task=%s', task.get('id'), exc_info=True)


def confirm(task: dict, round_num: int):
    attempt = task.get('_projectMessageAttempt')
    if not attempt or not attempt['ids']:
        return
    try:
        owner, recipient, project = identity(task)
        if (owner, recipient, project) != (attempt['owner'], attempt['recipient'], attempt['project']):
            return
        ids = list(set(attempt['ids']) & set((task.get('_verifiedMessageInputIds') or {}).get('project') or []))
        if not ids:
            return
        cfg = task.get('config') or {}
        ProjectMailbox(owner, project, recipient).confirm(ids, task['id'], round_num,
            turn_id=str(cfg.get('_turnId') or ''), attempt_id=str(cfg.get('_attemptId') or ''))
        task.pop('_projectMessageAttempt', None)
    except Exception:
        logger.warning('Project message consumption ACK uncertain task=%s', task.get('id'), exc_info=True)
