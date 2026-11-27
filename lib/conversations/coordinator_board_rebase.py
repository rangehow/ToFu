"""Preserve intent when a Coordinator task-board CAS races another writer.

``guard_board_build`` permits independent field changes to rebase, but never
replays a full replacement or an overlapping field edit over unseen changes.
It is deliberately independent of the storage backend and the model tool view.
"""
from collections import Counter
from copy import deepcopy


class TaskBoardChanged(ValueError):
    """A write was not applied because the board changed underneath its intent."""

    execution_started = False
    recovery = ('Read the current board with update_task_progress(read={}) and reconcile the intended change. '
                'If a fresh read cannot be established, use changes or start a new turn.')

    def __init__(self):
        super().__init__('The task board changed; ' + self.recovery)


_MISSING = object()
_NO_INTENT = object()
_UNOBSERVED = object()


def _model_batch(context):
    """The provider response that authored a call, not its tool ordinal."""
    if context is None:
        return None  # Trusted direct calls have no parallel model response.
    entry = context if isinstance(context, dict) else getattr(context, 'round_entry', None)
    if not isinstance(entry, dict):
        return ('unknown-model-batch',)
    from lib.tool_results.tool_round_identity import execution_batch_key, execution_llm_round
    if execution_llm_round(entry) is None:
        # With no response identity, a read cannot prove that a sibling has
        # observed it. Fail closed rather than treating it as an earlier read.
        return ('unknown-model-batch',)
    return execution_batch_key(entry)


def visible_board_snapshot(task, scope, context=None):
    """A full snapshot from a prior model response, never a sibling's result."""
    snapshot = task.get('_coordinatorBoardRead')
    batch = _model_batch(context)
    if isinstance(snapshot, dict) and batch is not None and snapshot.get('batch') == batch:
        snapshot = snapshot.get('beforeBatch')
    if not isinstance(snapshot, dict) or snapshot.get('scope') != scope:
        return None
    revision = snapshot.get('revision')
    if type(revision) is not int or revision < 0:
        return None
    return snapshot


def remember_board_snapshot(task, scope, board, context=None):
    """Remember only a complete model-visible observation or authored board."""
    batch = _model_batch(context)
    previous = task.get('_coordinatorBoardRead')
    if isinstance(previous, dict) and batch is not None and previous.get('batch') == batch:
        previous = previous.get('beforeBatch')
    if isinstance(previous, dict):
        # Only the immediately preceding response is needed; do not retain a chain.
        previous = {key: value for key, value in previous.items() if key != 'beforeBatch'}
    snapshot = {'scope': dict(scope), 'revision': _revision(board), 'board': deepcopy(board)}
    if batch is not None:
        snapshot['batch'] = batch
        snapshot['beforeBatch'] = previous
    task['_coordinatorBoardRead'] = snapshot


def _revision(board):
    return board['revision'] if board is not None else 0


def check_replacement_removals(snapshot, request):
    """An omitted row is removed only when its title was explicitly named.

    A full board read can be spilled or clipped before the model sees it. Its
    server-side snapshot alone is not proof that an omission was intentional.
    """
    previous = (snapshot or {}).get('board') or {}
    before = Counter(row['title'] for row in previous.get('tasks', ()))
    after = Counter(row['title'] for row in request['tasks'])
    removed = before - after
    named = Counter(request.get('remove_titles') or ())
    if removed != named:
        raise ValueError('For a complete replacement, explicitly list every omitted task title in '
                         'remove_titles (repeat duplicate titles), or keep those tasks on the board.')


def check_checklist_removals(snapshot, todos):
    """A checklist cannot implicitly remove unfinished or completed board rows."""
    previous = (snapshot or {}).get('board') or {}
    active = Counter(row['title'] for row in previous.get('tasks', ()) if row['status'] != 'cancelled')
    retained = Counter(row['content'] for row in todos)
    if active - retained:
        raise ValueError('The checklist would remove board tasks. Keep them, or explicitly remove '
                         'them with update_task_progress after reading the complete board.')


def _task(board, title):
    matches = [task for task in (board or {}).get('tasks', ()) if task['title'] == title]
    if len(matches) > 1:
        raise TaskBoardChanged()
    return matches[0] if matches else None


def _changed_field(before, current, field, desired=_NO_INTENT):
    old = (before or {}).get(field, _MISSING)
    new = (current or {}).get(field, _MISSING)
    return old != new and (desired is _NO_INTENT or desired != new)


def _check_patch(before, current, request):
    if 'summary' in request and _changed_field(before, current, 'summary', request['summary']):
        raise TaskBoardChanged()
    for change in request.get('changes', ()):
        old = _task(before, change['title'])
        new = _task(current, change['title'])
        # A deleted target must not be resurrected, and a new row must not
        # accidentally become an edit of a row another writer just introduced.
        if (old is None) != (new is None):
            raise TaskBoardChanged()
        if old is None:
            continue
        fields = set(change) - {'title'}
        # A status change changes the meaning of progress, reason and blocker.
        fields.add('status')
        if 'status' in change:
            fields.update(('reason', 'blocker'))
        for field in fields:
            desired = change.get(field, _NO_INTENT)
            if field in {'reason', 'blocker'} and desired is None:
                desired = _MISSING
            if _changed_field(old, new, field, desired):
                raise TaskBoardChanged()


def guard_board_build(build, *, request=None, replacement=False, observed=_UNOBSERVED):
    """Rebuild a CAS candidate only when the concurrent change preserves intent.

    The first call captures the board on which the submitted candidate was
    based. Subsequent calls occur only after a confirmed storage conflict or a
    failed preparation. Metadata-only head writes may always be retried.
    """
    unset = object()
    baseline = deepcopy(observed) if observed is not _UNOBSERVED else unset

    def guarded(previous):
        nonlocal baseline
        if baseline is unset:
            baseline = deepcopy(previous)
        elif _revision(baseline) != _revision(previous):
            if replacement:
                raise TaskBoardChanged()
            _check_patch(baseline, previous, request or {})
        return build(previous)

    return guarded
