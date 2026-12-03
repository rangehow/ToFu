"""Coordinator task history: every task the Coordinator's board ever showed."""
from __future__ import annotations

import difflib  # noqa: F401
import hashlib  # noqa: F401
import json  # noqa: F401
import re  # noqa: F401
import time
import uuid
from collections import deque  # noqa: F401
from copy import deepcopy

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
_RANK = {g: i for i, g in enumerate(GROUPS)}
_CURSOR = re.compile(r'^(\d+)\.(\d+)\.([0-9a-f]{32})\.([0-9a-f]{16})$')


def title_key(title):
    return _rb.call('task_history', {'action': 'title_key', 'title': title})


def _unique_key(title, revision, index):
    return _rb.invoke('task_history', 'unique_key', title=title, revision=int(revision), index=int(index))


def scope_prefix(scope):
    return _rb.call('task_history', {'action': 'scope_prefix', 'scope': scope})


def _returning_key(title, unavailable, before_revision, history):
    return _rb.invoke('task_history', 'returning_key', title=title, unavailable=list(unavailable),
                      before_revision=int(before_revision), history=history)


def plan_transition(previous, previous_keys, board, *, get_record=None, read_history=None):
    if get_record is None and read_history is None:
        return _rb.invoke('task_history', 'plan_transition_in_memory', previous=previous,
            previous_keys=list(previous_keys or ()), board=board, history={}, use_returning_history=False)
    keys = _rb.invoke('task_history', 'plan_transition_match_existing',
        previous=previous, previous_keys=list(previous_keys or ()), board=board)
    old_keys, taken, history = list(previous_keys or ()), {k for k in keys if k}, None
    titles, rev = [t['title'] for t in board['tasks']], board['revision']
    for idx, title in enumerate(titles):
        if keys[idx] is not None:
            continue
        base, key = title_key(title), None
        if previous is not None and read_history is not None and titles.count(title) == 1:
            if history is None:
                history = read_history()
            key = _returning_key(title, taken.union(old_keys), previous['revision'], history)
        if key is None and base not in taken and (get_record is None or get_record(base) is None):
            key = base
        keys[idx] = key if key is not None else _unique_key(title, rev, idx)
        taken.add(keys[idx])
    return keys


def _translations(translation, target):
    return {e['source']: e['text'] for e in translation['texts']} if translation and translation['target'] == target else {}


def task_texts(record):
    return _rb.call('task_history', {'action': 'task_texts', 'record': record})


def _translate_record(record, target, known):
    updated = _rb.invoke('task_history', 'translate_record', record=record, target=target, known=dict(known))
    record.clear(); record.update(updated)


def _carry_translation(record, stored, board_translation, target):
    updated = _rb.invoke('task_history', 'carry_translation', record=record, stored=stored,
                         board_translation=board_translation, target=target)
    record.clear(); record.update(updated)


def apply_board(records, scope, previous, previous_keys, board, keys, *, touched=None):
    res = _rb.invoke('task_history', 'apply_board', records=records, scope=scope, previous=previous,
        previous_keys=list(previous_keys or ()), board=board, keys=list(keys),
        touched=list(touched) if touched is not None else None)
    records.clear(); records.update(res['records'])
    return set(res['changed'])


def fold_boards(scope, boards):
    res = _rb.invoke('task_history', 'fold_boards', scope=scope, boards=list(boards))
    return res['records'], res['keys']


def boards_from_rounds(rounds):
    boards = []
    for c in _rb.invoke('task_history', 'boards_from_rounds_candidates', rounds=list(rounds)):
        try:
            validate_progress({'summary': c['summary'], 'tasks': c['tasks']}, 'progressRequest')
        except (TypeError, ValueError, KeyError):
            continue
        boards.append(c)
    return boards


def transcript_boards(scope):
    from lib.conversations.repository import get_conversation
    owner, conv = scope['owner'], scope['coordinatorId']
    total = (get_conversation(conv, user_id=owner, message_window=1) or {}).get('msg_count')
    if type(total) is not int or total < 1:
        return []
    rounds = []
    for i in range(total):
        snap = get_conversation(conv, user_id=owner, message_window=1, before_sequence=i + 1)
        for m in (snap or {}).get('messages') or ():
            if isinstance(m, dict):
                rounds.extend(e for e in m.get('toolRounds') or ()
                              if isinstance(e, dict) and e.get('toolName') in ('update_task_progress', 'todo_write'))
    return boards_from_rounds(rounds)


class _Records:
    def __init__(self, client, scope):
        self.client, self.scope, self.prefix = client, scope, scope_prefix(scope)

    def get(self, key):
        return self.client().query('record.get', {'namespace': NAMESPACE, 'key': self.prefix + key})

    def put(self, key, value, version):
        validate_progress(value, 'progressHistoryRecord')
        self.client(write=True).command('record.put', {'namespace': NAMESPACE, 'key': self.prefix + key,
            'value': value, 'expected_version': version}, 'coordinator-progress-history:' + uuid.uuid4().hex)

    def all(self):
        records, after = {}, ''
        while True:
            payload = {'namespace': NAMESPACE, 'prefix': self.prefix, 'limit': _RECORD_LIST_LIMIT,
                       **({'after_key': after} if after else {})}
            rows = self.client().query('record.list', payload) or []
            for r in rows:
                val, key = r['value'], r['key'][len(self.prefix):]
                if not isinstance(val, dict) or val.get('scope') != self.scope or val.get('key') != key:
                    raise StorageError('database_integrity', 'Invalid Coordinator task history record')
                records[key] = val
            if len(rows) < _RECORD_LIST_LIMIT:
                return records
            after = rows[-1]['key']


def prepare_board_history(scope, previous, previous_keys, board, *, client,
                          read_transcript=transcript_boards, translation=None, translation_target=None):
    records = _Records(client, scope)
    if previous is not None and previous_keys is None:
        try:
            earlier = [i for i in read_transcript(scope) if i['revision'] < previous['revision']]
        except Exception:
            logger.warning('[TaskHistory] transcript of %s unreadable; history seeds at the next board write',
                           scope['coordinatorId'], exc_info=True)
            return None, []
        folded, keys = fold_boards(scope, [*earlier, previous, board])
        for k, v in folded.items():
            row = records.get(k)
            _carry_translation(v, row['value'].get('translation') if row else None, translation, translation_target)
        return keys, list(folded.values())
    rows = {}
    read_key = lambda k: rows[k] if k in rows else rows.setdefault(k, records.get(k))
    read_val = lambda k: r['value'] if (r := read_key(k)) is not None else None
    keys = plan_transition(previous, previous_keys, board, get_record=read_val, read_history=records.all)
    before, present = dict(zip(previous_keys or (), (previous or {}).get('tasks', ()))), set(keys)
    touched = {k for k, t in zip(keys, board['tasks']) if before.get(k) != t} | {k for k in before if k not in present}
    loaded = {k: r['value'] for k in touched if (r := read_key(k)) is not None}
    changed = apply_board(loaded, scope, previous, previous_keys, board, keys, touched=touched)
    for k in changed:
        _carry_translation(loaded[k], loaded[k].get('translation'), translation, translation_target)
    return keys, [loaded[k] for k in sorted(changed)]


def _indexed(row, committed):
    return bool(_rb.invoke('task_history', 'is_indexed', row=row, committed=committed))


def index_committed_history(head, *, client):
    if not head or not head.get('historyDelta'):
        return
    records = _Records(client, head['scope'])
    for val in head['historyDelta']:
        row = records.get(val['key'])
        if not _indexed(row['value'] if row else None, val):
            records.put(val['key'], val, row['version'] if row else 0)


def untranslated_history_texts(scope, target, *, client):
    texts = []
    for rec in _Records(client, scope).all().values():
        if 'departedAt' in rec:
            known = _translations(rec.get('translation'), target)
            texts.extend(t for t in task_texts(rec) if t not in known)
    return list(dict.fromkeys(texts))


def attach_history_translation(scope, target, translations, *, client):
    accepted = {s: n for s, t in translations.items() if (n := ' '.join(t.split()))}
    records, changed = _Records(client, scope), 0
    for key, val in records.all().items():
        if 'departedAt' not in val or not any(t in accepted for t in task_texts(val)):
            continue
        for _ in range(POLICY['casAttempts']):
            row = records.get(key)
            if row is None:
                break
            rec = deepcopy(row['value'])
            _translate_record(rec, target, {**_translations(rec.get('translation'), target), **accepted})
            if rec == row['value']:
                break
            try:
                records.put(key, rec, row['version'])
                changed += 1; break
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
        else:
            raise StorageError('database_conflict', 'Task history changed concurrently; translation not attached')
    return changed


def due_outcome(entry, now):
    return _rb.invoke('task_history', 'due_outcome', entry=entry, now_ms=int(now))


def _entry(record, *, board=None, task=None, now):
    return _rb.invoke('task_history', 'build_history_entry', record=record, board=board, task=task, now_ms=int(now))


class CoordinatorTaskHistory:
    def __init__(self, owner, project, *, client=None, bindings=None, clock=time.time):
        self.progress = CoordinatorTaskProgress(owner, project, client=client, bindings=bindings, clock=clock)
        self.clock = clock

    def read(self, *, group=None, query='', cursor=None):
        val = _rb.invoke('task_history', 'validate_history_query', groups=list(GROUPS), group=group, query=query, cursor=cursor)
        binding, head, entries, recorded = self._committed_entries()
        page = _rb.invoke('task_history', 'build_history_page', groups=list(GROUPS), page_size=int(PAGE_SIZE),
            project_path=self.progress.project, conversation_id=binding['conversationId'],
            binding_revision=binding['revision'], recorded=bool(recorded),
            translation=head.get('translation') if head else None, entries=entries,
            group=group, needle=val['needle'], after=val['after'])
        return validate_progress(page, 'progressHistoryPage')

    def tasks(self, conversation_id):
        return self._committed_entries(conversation_id)[2]

    def _committed_entries(self, conversation_id=None):
        for _ in range(POLICY['casAttempts']):
            scope, binding, head = self.progress.current()
            if scope is None or (conversation_id is not None and scope['coordinatorId'] != conversation_id):
                return binding, None, [], True
            entries, recorded = self._entries(scope, head)
            cur_scope, _, cur = self.progress.current()
            if scope == cur_scope and (head or {}).get('board') == (cur or {}).get('board'):
                return binding, head, entries, recorded
        raise StorageError('database_conflict', 'Task history changed while being read')

    def _entries(self, scope, head):
        now, board, keys, recorded = int(self.clock() * 1000), head['board'] if head else None, head.get('taskKeys') if head else None, True
        if board is not None and keys is None:
            recorded, keys = False, plan_transition(None, None, board)
            shown = {k: {'key': k, 'title': t['title'], 'status': t['status'], 'firstSeenAt': board['updatedAt'],
                         'lastSeenAt': board['updatedAt'], 'changedAt': board['updatedAt']} for k, t in zip(keys, board['tasks'])}
        else:
            shown = _Records(self.progress.client, scope).all() if head else {}
            if head:
                shown = {k: r for k, r in shown.items() if r['changedRevision'] <= board['revision']}
                for r in head.get('historyDelta', ()):
                    if not _indexed(shown.get(r['key']), r):
                        shown[r['key']] = r
        on_board = dict(zip(keys or (), board['tasks'] if board else ()))
        entries = [_entry(r, board=board, task=on_board.get(k), now=now) for k, r in shown.items()]
        entries.extend(_entry({'key': k, 'title': t['title'], 'status': t['status'], 'firstSeenAt': board['updatedAt'],
                               'lastSeenAt': board['updatedAt'], 'changedAt': board['updatedAt']}, board=board, task=t, now=now)
                       for k, t in on_board.items() if k not in shown)
        return entries, recorded
