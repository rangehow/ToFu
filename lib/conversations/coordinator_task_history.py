"""Coordinator task history: every task the Coordinator's board ever showed.

Identity alignment (SequenceMatcher), board folding, transcript candidate
replay, translation carrying, entry building, query validation, and cursor
pagination run single-path in Rust via ``tofu-turn-lifecycle-cli``.
"""
from __future__ import annotations

from collections import deque  # noqa: F401 (read by legacy AST-captured history tests)
from copy import deepcopy
import difflib  # noqa: F401
import hashlib  # noqa: F401
import json  # noqa: F401
import re  # noqa: F401
import time
import uuid

from lib.conversations import _rust_bridge as _rb
from lib.conversations.coordinator_progress import (
    CONTRACT, POLICY, CoordinatorTaskProgress, board_from_plan, board_from_update,  # noqa: F401
    validate_progress)
from lib.log import get_logger
from lib.storage.errors import StorageError

logger = get_logger(__name__)

NAMESPACE = POLICY['historyNamespace']
GROUPS = tuple(CONTRACT['$defs']['progressHistoryGroup']['enum'])
PAGE_SIZE = CONTRACT['$defs']['progressHistoryPage']['properties']['tasks']['maxItems']
_RECORD_LIST_LIMIT = 1000
_OPEN = frozenset({'pending', 'in_progress'})
_RANK = {group: rank for rank, group in enumerate(GROUPS)}
_CURSOR = re.compile(r'^(\d+)\.(\d+)\.([0-9a-f]{32})\.([0-9a-f]{16})$')


def title_key(title):
    """Candidate key of the first identity a title starts, not proof of a returning identity."""
    return _rb.call('task_history', {'action': 'title_key', 'title': title})


def _unique_key(title, revision, index):
    return _rb.invoke('task_history', 'unique_key', title=title, revision=int(revision), index=int(index))


def scope_prefix(scope):
    return _rb.call('task_history', {'action': 'scope_prefix', 'scope': scope})


def _returning_key(title, unavailable, before_revision, history):
    return _rb.invoke('task_history', 'returning_key',
        title=title, unavailable=list(unavailable), before_revision=int(before_revision), history=history,
    )


def plan_transition(previous, previous_keys, board, *, get_record=None, read_history=None):
    """The key of each task of ``board``, in board order (the identity rule)."""
    if get_record is None and read_history is None:
        return _rb.invoke('task_history', 'plan_transition_in_memory',
            previous=previous, previous_keys=list(previous_keys or ()), board=board, history={},
            use_returning_history=False,
        )
    keys = _rb.invoke('task_history', 'plan_transition_match_existing',
        previous=previous, previous_keys=list(previous_keys or ()), board=board,
    )
    old_keys = list(previous_keys or ())
    taken = {key for key in keys if key}
    history = None
    titles = [task['title'] for task in board['tasks']]
    revision = board['revision']
    for index, title in enumerate(titles):
        if keys[index] is not None:
            continue
        base = title_key(title)
        key = None
        if previous is not None and read_history is not None and titles.count(title) == 1:
            if history is None:
                history = read_history()
            key = _returning_key(title, taken.union(old_keys), previous['revision'], history)
        if key is None and base not in taken and (get_record is None or get_record(base) is None):
            key = base
        keys[index] = key if key is not None else _unique_key(title, revision, index)
        taken.add(keys[index])
    return keys


def _translations(translation, target):
    if not translation or translation['target'] != target:
        return {}
    return {entry['source']: entry['text'] for entry in translation['texts']}


def task_texts(record):
    """A task's own translatable texts, in display order."""
    return _rb.call('task_history', {'action': 'task_texts', 'record': record})


def _translate_record(record, target, known):
    updated = _rb.invoke('task_history', 'translate_record', record=record, target=target, known=dict(known))
    record.clear()
    record.update(updated)


def _carry_translation(record, stored, board_translation, target):
    updated = _rb.invoke('task_history', 'carry_translation',
        record=record, stored=stored, board_translation=board_translation, target=target,
    )
    record.clear()
    record.update(updated)


def apply_board(records, scope, previous, previous_keys, board, keys, *, touched=None):
    """Fold one board write into ``records`` ({key: record}); returns the keys it changed."""
    res = _rb.invoke('task_history', 'apply_board',
        records=records, scope=scope, previous=previous, previous_keys=list(previous_keys or ()), board=board,
        keys=list(keys), touched=list(touched) if touched is not None else None,
    )
    records.clear()
    records.update(res['records'])
    return set(res['changed'])


def fold_boards(scope, boards):
    """Records and final keys of a board sequence (oldest first), folded in memory."""
    res = _rb.invoke('task_history', 'fold_boards', scope=scope, boards=list(boards))
    return res['records'], res['keys']


def boards_from_rounds(rounds):
    """Board revisions published by ``rounds`` (tool rounds in transcript order)."""
    candidates = _rb.invoke('task_history', 'boards_from_rounds_candidates', rounds=list(rounds))
    boards = []
    for candidate in candidates:
        try:
            validate_progress({'summary': candidate['summary'], 'tasks': candidate['tasks']}, 'progressRequest')
        except (TypeError, ValueError, KeyError):
            continue
        boards.append(candidate)
    return boards


def transcript_boards(scope):
    """``boards_from_rounds`` of the Coordinator's transcript, read one Turn at a time."""
    from lib.conversations.repository import get_conversation
    owner, conversation = scope['owner'], scope['coordinatorId']
    snapshot = get_conversation(conversation, user_id=owner, message_window=1)
    total = (snapshot or {}).get('msg_count')
    if type(total) is not int or total < 1:
        return []
    rounds = []
    for index in range(total):
        snapshot = get_conversation(conversation, user_id=owner, message_window=1,
                                    before_sequence=index + 1)
        for message in (snapshot or {}).get('messages') or ():
            if isinstance(message, dict):
                rounds.extend(entry for entry in message.get('toolRounds') or ()
                              if isinstance(entry, dict)
                              and entry.get('toolName') in ('update_task_progress', 'todo_write'))
    return boards_from_rounds(rounds)


class _Records:
    def __init__(self, client, scope):
        self.client = client
        self.scope = scope
        self.prefix = scope_prefix(scope)

    def get(self, key):
        return self.client().query('record.get', {'namespace': NAMESPACE, 'key': self.prefix + key})

    def put(self, key, value, version):
        validate_progress(value, 'progressHistoryRecord')
        self.client(write=True).command('record.put', {
            'namespace': NAMESPACE, 'key': self.prefix + key, 'value': value,
            'expected_version': version,
        }, 'coordinator-progress-history:' + uuid.uuid4().hex)

    def all(self):
        records, after = {}, ''
        while True:
            payload = {'namespace': NAMESPACE, 'prefix': self.prefix, 'limit': _RECORD_LIST_LIMIT}
            if after:
                payload['after_key'] = after
            rows = self.client().query('record.list', payload) or []
            for row in rows:
                value = row['value']
                key = row['key'][len(self.prefix):]
                if not isinstance(value, dict) or value.get('scope') != self.scope or value.get('key') != key:
                    raise StorageError('database_integrity', 'Invalid Coordinator task history record')
                records[key] = value
            if len(rows) < _RECORD_LIST_LIMIT:
                return records
            after = rows[-1]['key']


def prepare_board_history(scope, previous, previous_keys, board, *, client,
                          read_transcript=transcript_boards, translation=None, translation_target=None):
    """Plan keys and changed history values without publishing any records."""
    records = _Records(client, scope)
    if previous is not None and previous_keys is None:
        try:
            earlier = [item for item in read_transcript(scope) if item['revision'] < previous['revision']]
        except Exception:
            logger.warning('[TaskHistory] transcript of %s unreadable; history seeds at the next board write',
                           scope['coordinatorId'], exc_info=True)
            return None, []
        folded, keys = fold_boards(scope, [*earlier, previous, board])
        for key, value in folded.items():
            row = records.get(key)
            _carry_translation(value, row['value'].get('translation') if row else None,
                               translation, translation_target)
        return keys, list(folded.values())
    rows = {}

    def read_key(key):
        if key not in rows:
            rows[key] = records.get(key)
        return rows[key]

    def read_value(key):
        row = read_key(key)
        return row['value'] if row is not None else None

    keys = plan_transition(previous, previous_keys, board, get_record=read_value, read_history=records.all)
    before = dict(zip(previous_keys or (), (previous or {}).get('tasks', ())))
    present = set(keys)
    touched = {key for key, task in zip(keys, board['tasks']) if before.get(key) != task}
    touched.update(key for key in before if key not in present)
    loaded = {key: row['value'] for key in touched if (row := read_key(key)) is not None}
    changed = apply_board(loaded, scope, previous, previous_keys, board, keys, touched=touched)
    for key in changed:
        _carry_translation(loaded[key], loaded[key].get('translation'), translation, translation_target)
    return keys, [loaded[key] for key in sorted(changed)]


def _indexed(row, committed):
    return bool(_rb.invoke('task_history', 'is_indexed', row=row, committed=committed))


def index_committed_history(head, *, client):
    """Materialize a committed head's delta; repeated or delayed flushes are safe."""
    if not head or not head.get('historyDelta'):
        return
    records = _Records(client, head['scope'])
    for value in head['historyDelta']:
        row = records.get(value['key'])
        if _indexed(row['value'] if row else None, value):
            continue
        records.put(value['key'], value, row['version'] if row else 0)


def untranslated_history_texts(scope, target, *, client):
    """Texts of ``scope``'s tasks off the board without a ``target`` translation, each once."""
    texts = []
    for record in _Records(client, scope).all().values():
        if 'departedAt' in record:
            known = _translations(record.get('translation'), target)
            texts.extend(text for text in task_texts(record) if text not in known)
    return list(dict.fromkeys(texts))


def attach_history_translation(scope, target, translations, *, client):
    """Merge ``{text: translation}`` into ``scope``'s tasks off the board; returns how many changed."""
    accepted = {}
    for source, text in translations.items():
        normalized = ' '.join(text.split())
        if normalized:
            accepted[source] = normalized
    records, changed = _Records(client, scope), 0
    for key, value in records.all().items():
        if 'departedAt' not in value or not any(text in accepted for text in task_texts(value)):
            continue
        for _ in range(POLICY['casAttempts']):
            row = records.get(key)
            if row is None:
                break
            record = deepcopy(row['value'])
            _translate_record(record, target, {**_translations(record.get('translation'), target), **accepted})
            if record == row['value']:
                break
            try:
                records.put(key, record, row['version'])
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
                continue
            changed += 1
            break
        else:
            raise StorageError('database_conflict', 'Task history changed concurrently; translation not attached')
    return changed


def due_outcome(entry, now):
    """met, missed, open or withdrawn for a task carrying a due; None without one."""
    return _rb.invoke('task_history', 'due_outcome', entry=entry, now_ms=int(now))


def _entry(record, *, board=None, task=None, now):
    return _rb.invoke('task_history', 'build_history_entry', record=record, board=board, task=task, now_ms=int(now))


class CoordinatorTaskHistory:
    """Read every task the current binding's board ever showed, one page at a time."""

    def __init__(self, owner, project, *, client=None, bindings=None, clock=time.time):
        self.progress = CoordinatorTaskProgress(owner, project, client=client, bindings=bindings, clock=clock)
        self.clock = clock

    def read(self, *, group=None, query='', cursor=None):
        validated = _rb.invoke('task_history', 'validate_history_query',
            groups=list(GROUPS), group=group, query=query, cursor=cursor,
        )
        binding, head, entries, recorded = self._committed_entries()
        page = _rb.invoke('task_history', 'build_history_page',
            groups=list(GROUPS), page_size=int(PAGE_SIZE), project_path=self.progress.project,
            conversation_id=binding['conversationId'], binding_revision=binding['revision'],
            recorded=bool(recorded), translation=head.get('translation') if head else None, entries=entries,
            group=group, needle=validated['needle'], after=validated['after'],
        )
        return validate_progress(page, 'progressHistoryPage')

    def tasks(self, conversation_id):
        return self._committed_entries(conversation_id)[2]

    def _committed_entries(self, conversation_id=None):
        for _ in range(POLICY['casAttempts']):
            scope, binding, head = self.progress.current()
            if scope is None or (conversation_id is not None and scope['coordinatorId'] != conversation_id):
                return binding, None, [], True
            entries, recorded = self._entries(scope, head)
            current_scope, _, current = self.progress.current()
            if scope == current_scope and (head or {}).get('board') == (current or {}).get('board'):
                return binding, head, entries, recorded
        raise StorageError('database_conflict', 'Task history changed while being read')

    def _entries(self, scope, head):
        now = int(self.clock() * 1000)
        board = head['board'] if head else None
        keys = head.get('taskKeys') if head else None
        recorded = True
        if board is not None and keys is None:
            recorded = False
            keys = plan_transition(None, None, board)
            shown = {key: {'key': key, 'title': task['title'], 'status': task['status'],
                           'firstSeenAt': board['updatedAt'], 'lastSeenAt': board['updatedAt'],
                           'changedAt': board['updatedAt']} for key, task in zip(keys, board['tasks'])}
        else:
            shown = _Records(self.progress.client, scope).all() if head else {}
            if head:
                shown = {key: record for key, record in shown.items()
                         if record['changedRevision'] <= board['revision']}
                for record in head.get('historyDelta', ()):
                    if not _indexed(shown.get(record['key']), record):
                        shown[record['key']] = record
        on_board = dict(zip(keys or (), board['tasks'] if board else ()))
        entries = [_entry(record, board=board, task=on_board.get(key), now=now)
                   for key, record in shown.items()]
        entries.extend(_entry({'key': key, 'title': task['title'], 'status': task['status'],
                               'firstSeenAt': board['updatedAt'], 'lastSeenAt': board['updatedAt'],
                               'changedAt': board['updatedAt']}, board=board, task=task, now=now)
                       for key, task in on_board.items() if key not in shown)
        return entries, recorded
