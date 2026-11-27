"""Coordinator task history: every task the Coordinator's board ever showed.

The task board (``coordinator_progress``) keeps only the latest complete board,
so a task a later board omits disappears from it. This module keeps one durable
record per task identity of the current binding: created when the task first
appears, rewritten when it changes or leaves the board, never deleted by a later
board. It is a summary for the human, not evidence, and grants no authority
(docs/PROJECT_COORDINATION.md, "Task history").

Entry points:
- ``plan_transition``: the identity rule, which decides the key of each task of
  a new board from the previous board and its keys (pure).
- ``apply_board``: fold one board write into in-memory records (pure).
- ``prepare_board_history`` plans keys and a history delta without writes.
  The board head CAS publishes both. ``index_committed_history`` later
  materializes that committed delta into the existing task records.
- ``transcript_boards``: the board revisions the Coordinator's own transcript
  records (each ``update_task_progress`` and publishing ``todo_write`` round).
  A head written before task history has no ``taskKeys``; its first changed
  board seeds the history from them, so tasks dropped before this module
  existed are recovered.
- ``CoordinatorTaskHistory.read``: one page for the HTTP projection.
- ``untranslated_history_texts`` / ``attach_history_translation``: the display
  translation of tasks off the board (``progressTaskTranslation``), derived by
  the board's translation job. A task leaving the board carries the board's
  translation of its texts (``prepare_board_history``), so only tasks that left
  untranslated are sent to the translator.

Dependencies: ``coordinator_progress`` (contract, head, binding scope), the
storage record namespace ``taskProgress.historyNamespace`` and the conversation
repository (transcript seed). Owner identity is an explicit parameter.
"""
from __future__ import annotations

from collections import deque
from copy import deepcopy
import difflib
import hashlib
import json
import re
import time
import uuid

from lib.conversations.coordinator_progress import (
    CONTRACT, POLICY, CoordinatorTaskProgress, board_from_plan, board_from_update, validate_progress)
from lib.log import get_logger
from lib.storage.errors import StorageError

logger = get_logger(__name__)

NAMESPACE = POLICY['historyNamespace']
GROUPS = tuple(CONTRACT['$defs']['progressHistoryGroup']['enum'])
PAGE_SIZE = CONTRACT['$defs']['progressHistoryPage']['properties']['tasks']['maxItems']
# record.list's protocol maximum page.
_RECORD_LIST_LIMIT = 1000
_OPEN = frozenset({'pending', 'in_progress'})
_RANK = {group: rank for rank, group in enumerate(GROUPS)}
_CURSOR = re.compile(r'^(\d+)\.(\d+)\.([0-9a-f]{32})\.([0-9a-f]{16})$')


def _digest(*parts):
    return hashlib.sha256(json.dumps(parts, ensure_ascii=False).encode()).hexdigest()


def title_key(title):
    """Candidate key of the first identity a title starts, not proof of a returning identity."""
    return _digest('title', title)[:32]


def _unique_key(title, revision, index):
    return _digest('task', title, revision, index)[:32]


def scope_prefix(scope):
    return (str(scope['owner']) + ':'
            + _digest(scope['projectPath'], scope['coordinatorId'], scope['bindingRevision']) + ':')


def _returning_key(title, unavailable, before_revision, history):
    """Restore only an unambiguous departed record named by its current title."""
    matches = [key for key, record in history.items()
               if record['title'] == title and record['firstSeenRevision'] <= before_revision]
    if len(matches) != 1 or matches[0] in unavailable:
        return None
    key = matches[0]
    record = history[key]
    if 'departedRevision' in record and record['changedRevision'] <= before_revision:
        return key
    return None


def plan_transition(previous, previous_keys, board, *, get_record=None, read_history=None):
    """The key of each task of ``board``, in board order (the identity rule).

    1. A task keeps its identity while its title is unchanged.
    2. An in-place title edit keeps it: aligning both boards by title, exactly
       one task between the same unchanged neighbours was replaced by exactly
       one task, and the replaced task was still open or the new one keeps its
       finished status (a finished task is never continued by another task).
    3. An otherwise unmatched title can restore its unique departed record
       if the title still names it. An occupied title-derived key is not an
       alias for a task that was renamed. Ambiguous returns get fresh keys.
    """
    old = list((previous or {}).get('tasks', ()))
    old_keys = list(previous_keys or ())
    new = board['tasks']
    keys = [None] * len(new)
    slots = {}
    for index, task in enumerate(old):
        slots.setdefault(task['title'], deque()).append(index)
    for index, task in enumerate(new):
        if slots.get(task['title']):
            keys[index] = old_keys[slots[task['title']].popleft()]
    old_titles = {task['title'] for task in old}
    new_titles = {task['title'] for task in new}
    # Only a replacement that both introduces and removes titles can rename
    # a task. Ordinary status/note changes and additions need no sequence diff.
    candidates = (difflib.SequenceMatcher(a=[task['title'] for task in old],
                                         b=[task['title'] for task in new], autojunk=False).get_opcodes()
                  if old_titles - new_titles and new_titles - old_titles else ())
    for tag, i1, i2, j1, j2 in candidates:
        if tag != 'replace':
            continue
        # Tasks that only moved are matched by title above; they are not edits.
        removed = [index for index in range(i1, i2) if old[index]['title'] not in new_titles]
        added = [index for index in range(j1, j2) if new[index]['title'] not in old_titles]
        if len(removed) != 1 or len(added) != 1:
            continue
        before, after = old[removed[0]], new[added[0]]
        if before['status'] in _OPEN or before['status'] == after['status']:
            keys[added[0]] = old_keys[removed[0]]
    taken = {key for key in keys if key}
    history = None
    titles = [task['title'] for task in new]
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


def _content(record, task, at):
    """Write ``task``'s title, status, note and due into ``record``.

    A note or due a later board omits stays: the record keeps the last progress
    line and the last promise the task carried.
    """
    from lib.conversations.coordinator_commitments import due_ms
    if record['title'] != task['title']:
        former = [title for title in record.get('formerTitles', ()) if title != task['title']]
        if record['title'] not in former:
            former.append(record['title'])
        record['formerTitles'] = former
        record['title'] = task['title']
    if task['status'] == 'completed' and (record['status'] != 'completed' or 'completedAt' not in record):
        record['completedAt'] = at
    elif task['status'] != 'completed':
        record.pop('completedAt', None)
    record['status'] = task['status']
    if 'progress' in task:
        record['progress'] = task['progress']
    # A typed wait belongs to an open task only: a completed or cancelled one carries none.
    previous_blocker = record.get('blocker')
    if task['status'] in _OPEN and 'blocker' in task:
        record['blocker'] = task['blocker']
    else:
        record.pop('blocker', None)
    # A finished row stays reverse-lookupable: keep the last Worker a typed
    # active_dispatch blocker bound to this task identity, never a title match.
    # Closing the row clears its blocker, so the previous one still counts.
    blocker = (task.get('blocker') if task['status'] in _OPEN else None) or previous_blocker
    if isinstance(blocker, dict) and blocker.get('kind') == 'active_dispatch':
        assignment = blocker.get('assignmentId')
        if isinstance(assignment, str) and assignment:
            record['lastAssignmentId'] = assignment
    if 'due' in task:
        record['due'] = task['due']
        record['dueAt'] = due_ms(task['due'])


def _translations(translation, target):
    """``{source: text}`` of a translation when it is in ``target``."""
    if not translation or translation['target'] != target:
        return {}
    return {entry['source']: entry['text'] for entry in translation['texts']}


def task_texts(record):
    """A task's own translatable texts, in display order."""
    return list(dict.fromkeys(record[field] for field in ('title', 'progress', 'reason') if field in record))


def _translate_record(record, target, known):
    """Keep in ``record`` the ``target`` translations of its current texts that ``known`` has."""
    texts = [{'source': text, 'text': known[text]} for text in task_texts(record) if text in known]
    if texts:
        record['translation'] = {'target': target, 'texts': texts}
    else:
        record.pop('translation', None)


def _carry_translation(record, stored, board_translation, target):
    """Carry the board's ``target`` translation into ``record`` beside its ``stored`` one.

    Without a reading language the record keeps its stored translation, pruned to
    the texts it still carries; another language replaces it.
    """
    if target is None:
        target = stored['target'] if stored else None
        if target is None:
            record.pop('translation', None)
            return
    known = {**_translations(stored, target), **_translations(board_translation, target)}
    _translate_record(record, target, known)


def apply_board(records, scope, previous, previous_keys, board, keys, *, touched=None):
    """Fold one board write into ``records`` ({key: record}); returns the keys it changed.

    ``touched`` limits the fold to those keys (the live path loads only changed
    tasks); every other key is assumed unchanged.
    """
    at, revision = board['updatedAt'], board['revision']
    changed = set()
    before = dict(zip(previous_keys or (), (previous or {}).get('tasks', ())))
    for key, task in zip(keys, board['tasks']):
        if touched is not None and key not in touched:
            continue
        record = records.get(key)
        if record is None:
            record = {'scope': scope, 'key': key, 'title': task['title'], 'status': task['status'],
                      'firstSeenAt': at, 'firstSeenRevision': revision,
                      'lastSeenAt': at, 'lastSeenRevision': revision,
                      'changedAt': at, 'changedRevision': revision}
            _content(record, task, at)
            records[key] = record
            changed.add(key)
            continue
        updated = deepcopy(record)
        updated.pop('departedAt', None)
        updated.pop('departedRevision', None)
        updated.pop('reason', None)  # Current reasons come from the committed board, not this candidate.
        _content(updated, task, at)
        if updated != record or task.get('reason') != before.get(key, {}).get('reason'):
            updated.update(lastSeenAt=at, lastSeenRevision=revision, changedAt=at, changedRevision=revision)
            records[key] = updated
            changed.add(key)
    present = set(keys)
    for key, task in before.items():
        if key in present or (touched is not None and key not in touched):
            continue
        record = records.get(key)
        if record is None:
            # The previous board showed it, so the history must too.
            record = {'scope': scope, 'key': key, 'title': task['title'], 'status': task['status'],
                      'firstSeenAt': previous['updatedAt'], 'firstSeenRevision': previous['revision'],
                      'lastSeenAt': previous['updatedAt'], 'lastSeenRevision': previous['revision'],
                      'changedAt': previous['updatedAt'], 'changedRevision': previous['revision']}
            _content(record, task, previous['updatedAt'])
        elif 'departedAt' in record:
            continue
        else:
            record = deepcopy(record)
        # The removed row is from the committed previous board, not a staged history write.
        _content(record, task, previous['updatedAt'])
        if task['status'] == 'cancelled' and 'reason' in task:
            record['reason'] = task['reason']
        else:
            record.pop('reason', None)
        record.update(lastSeenAt=previous['updatedAt'], lastSeenRevision=previous['revision'],
                      departedAt=at, departedRevision=revision, changedAt=at, changedRevision=revision)
        records[key] = record
        changed.add(key)
    return changed


def fold_boards(scope, boards):
    """Records and final keys of a board sequence (oldest first), folded in memory."""
    records, previous, previous_keys = {}, None, None
    for board in boards:
        keys = plan_transition(previous, previous_keys, board, get_record=records.get,
                               read_history=lambda: records)
        apply_board(records, scope, previous, previous_keys, board, keys)
        previous, previous_keys = board, keys
    return records, previous_keys


def _json_value(value):
    if isinstance(value, str):
        try:
            return json.loads(value)
        except ValueError:
            return None
    return value


def boards_from_rounds(rounds):
    """Board revisions published by ``rounds`` (tool rounds in transcript order).

    Publishing rounds carry the board revision in ``coordinatorProgress``
    result metadata. Older ``update_task_progress`` rounds instead named it
    in ``toolContent``. A publishing ``todo_write`` leaves the board
    ``board_from_plan`` derives from the board before it. Unchanged writes
    add nothing. A revision that starts again at 1 is a new binding's board,
    which restarts the sequence.
    """
    boards = []
    for entry in rounds:
        name = entry.get('toolName')
        if name not in ('update_task_progress', 'todo_write'):
            continue
        arguments = _json_value(entry.get('toolArgs'))
        if not isinstance(arguments, dict):
            continue
        at = entry.get('tEnd') or entry.get('tStart')
        if type(at) is not int or at < 0:
            continue
        revision = None
        for result in entry.get('results') or ():
            hint = result.get('coordinatorProgress') if isinstance(result, dict) else None
            if isinstance(hint, dict):
                revision = hint.get('revision')
        if name == 'update_task_progress':
            content = _json_value(entry.get('toolContent'))
            if not isinstance(content, dict):
                continue
            details = content.get('details') if isinstance(content.get('details'), dict) else {}
            committed_error = (content.get('code') == 'task_board_post_commit_failure'
                               and details.get('committed') is True and revision is not None)
            if content.get('changed') is not True and not committed_error:
                continue
            if revision is None:
                # Historical rounds predate the out-of-band progress receipt.
                revision = content.get('revision')
        if type(revision) is not int or revision < 1:
            continue
        if boards and revision <= boards[-1]['revision']:
            if revision != 1:
                continue
            boards = []
        try:
            previous = boards[-1] if boards else None
            if name == 'todo_write':
                request = board_from_plan(previous, arguments.get('todos') or [], arguments.get('explanation') or '')
            else:
                # A patch can be replayed only onto its actual preceding revision.
                if 'changes' in arguments and revision != (previous['revision'] + 1 if previous else 1):
                    continue
                request = board_from_update(previous, arguments)
            if request is None:
                continue
            validate_progress(request, 'progressRequest')
        except (TypeError, ValueError, KeyError):
            continue
        boards.append({'revision': revision, 'updatedAt': at, 'summary': request['summary'],
                       'tasks': deepcopy(request['tasks'])})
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
    """An indexed revision wins only if newer or equal apart from display translation."""
    if row is None:
        return False
    if row['changedRevision'] != committed['changedRevision']:
        return row['changedRevision'] > committed['changedRevision']
    return ({key: value for key, value in row.items() if key != 'translation'}
            == {key: value for key, value in committed.items() if key != 'translation'})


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
    """Texts of ``scope``'s tasks off the board without a ``target`` translation, each once.

    Tasks on the board are the board translation's (``untranslated_texts``).
    """
    texts = []
    for record in _Records(client, scope).all().values():
        if 'departedAt' in record:
            known = _translations(record.get('translation'), target)
            texts.extend(text for text in task_texts(record) if text not in known)
    return list(dict.fromkeys(texts))


def attach_history_translation(scope, target, translations, *, client):
    """Merge ``{text: translation}`` into ``scope``'s tasks off the board; returns how many changed.

    Another ``target`` replaces a task's stored translation. Whitespace runs
    collapse to one space; empty translations are skipped. A record
    written concurrently is re-read and merged again.
    """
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
    if 'dueAt' not in entry:
        return None
    if entry['status'] == 'cancelled':
        return 'withdrawn'
    if entry['status'] == 'completed':
        return 'met' if entry.get('completedAt', entry['changedAt']) <= entry['dueAt'] else 'missed'
    return 'missed' if now > entry['dueAt'] else 'open'


def _entry(record, *, board=None, task=None, now):
    """The shown task: a record, overlaid by its current board task when on the board."""
    entry = {name: deepcopy(record[name]) for name in (
        'key', 'title', 'formerTitles', 'status', 'progress', 'reason', 'blocker', 'due', 'dueAt',
        'firstSeenAt', 'lastSeenAt', 'changedAt', 'departedAt', 'completedAt',
        'lastAssignmentId') if name in record}
    if task is not None:
        _content(entry, task, board['updatedAt'])
        if 'reason' in task:
            entry['reason'] = task['reason']
        else:
            entry.pop('reason', None)
        if 'blocker' not in task:
            entry.pop('blocker', None)
        entry.pop('departedAt', None)
        entry['lastSeenAt'] = board['updatedAt']
    elif 'translation' in record:
        entry['translation'] = deepcopy(record['translation'])
    entry['onBoard'] = task is not None
    entry['dropped'] = task is None and entry['status'] in _OPEN
    outcome = due_outcome(entry, now)
    if outcome:
        entry['dueOutcome'] = outcome
    return entry


def _group(entry):
    return 'dropped' if entry['dropped'] else entry['status']


def _order(entry):
    return _RANK[_group(entry)], -entry['changedAt'], entry['key']


def _fingerprint(group, query):
    return _digest('history-page', group or '', query)[:16]


class CoordinatorTaskHistory:
    """Read every task the current binding's board ever showed, one page at a time."""

    def __init__(self, owner, project, *, client=None, bindings=None, clock=time.time):
        self.progress = CoordinatorTaskProgress(owner, project, client=client, bindings=bindings, clock=clock)
        self.clock = clock

    def read(self, *, group=None, query='', cursor=None):
        if group is not None and group not in _RANK:
            raise ValueError('group must be one of ' + ', '.join(GROUPS))
        if not isinstance(query, str):
            raise ValueError('q must be text')
        needle = ' '.join(query.split()).casefold()
        after = None
        if cursor:
            match = _CURSOR.match(cursor) if isinstance(cursor, str) else None
            if match is None or match.group(4) != _fingerprint(group, needle):
                raise ValueError('cursor does not belong to this history query')
            after = (int(match.group(1)), -int(match.group(2)), match.group(3))
        binding, head, entries, recorded = self._committed_entries()
        page = {'projectPath': self.progress.project, 'conversationId': binding['conversationId'],
                'bindingRevision': binding['revision'], 'recorded': recorded,
                'counts': {name: 0 for name in GROUPS}, 'tasks': [], 'nextCursor': None,
                'coverage': 'complete'}
        translation = head.get('translation') if head else None
        if translation:
            page['translation'] = deepcopy(translation)
        shown_as = {item['source']: item['text'] for item in translation['texts']} if translation else {}
        if needle:
            def texts(entry):
                written = (entry['title'], entry.get('progress', ''), entry.get('reason', ''), *entry.get('formerTitles', ()))
                own = [item['text'] for item in entry.get('translation', {}).get('texts', ())]
                return (*written, *own, *(shown_as[text] for text in written if text in shown_as))
            entries = [entry for entry in entries if any(needle in text.casefold() for text in texts(entry))]
        for entry in entries:
            page['counts'][_group(entry)] += 1
        if group is not None:
            entries = [entry for entry in entries if _group(entry) == group]
        entries.sort(key=_order)
        if after is not None:
            entries = [entry for entry in entries if _order(entry) > after]
        page['tasks'] = entries[:PAGE_SIZE]
        if len(entries) > PAGE_SIZE:
            last = page['tasks'][-1]
            rank, changed, key = _order(last)
            page['nextCursor'] = f'{rank}.{-changed}.{key}.{_fingerprint(group, needle)}'
            page['coverage'] = 'page'
        return validate_progress(page, 'progressHistoryPage')

    def tasks(self, conversation_id):
        """Every shown task of the binding whose Coordinator is ``conversation_id`` (unpaged), else [].

        The lead deliverables projection resolves report task titles and derives
        each completed task's automatic work report from these.
        """
        return self._committed_entries(conversation_id)[2]

    def _committed_entries(self, conversation_id=None):
        for _ in range(POLICY['casAttempts']):
            scope, binding, head = self.progress.current()
            if scope is None or (conversation_id is not None and scope['coordinatorId'] != conversation_id):
                return binding, None, [], True
            entries, recorded = self._entries(scope, head)
            # The index may advance while it is being paged. Fence it against
            # the board revision, not independent display-translation changes.
            current_scope, _, current = self.progress.current()
            if scope == current_scope and (head or {}).get('board') == (current or {}).get('board'):
                return binding, head, entries, recorded
        raise StorageError('database_conflict', 'Task history changed while being read')

    def _entries(self, scope, head):
        """Every shown task and whether the history is recorded (a pre-history head is not)."""
        now = int(self.clock() * 1000)
        board = head['board'] if head else None
        keys = head.get('taskKeys') if head else None
        recorded = True
        if board is not None and keys is None:
            # The head predates task history; its next changed board seeds it.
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
