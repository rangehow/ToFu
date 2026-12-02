"""Preserve intent when a Coordinator task-board CAS races another writer.

Removal checks and overlapping field-conflict detection run single-path in Rust
via ``tofu-turn-lifecycle-cli``.
"""
from copy import deepcopy

from lib.conversations import _rust_bridge as _rb


class TaskBoardChanged(ValueError):
    """A write was not applied because the board changed underneath its intent."""

    execution_started = False
    recovery = ('Read the current board with update_task_progress(read={}) and reconcile the intended change. '
                'If a fresh read cannot be established, use changes or start a new turn.')

    def __init__(self):
        super().__init__('The task board changed; ' + self.recovery)


_UNOBSERVED = object()


def _model_batch(context):
    """The provider response that authored a call, not its tool ordinal."""
    if context is None:
        return None
    entry = context if isinstance(context, dict) else getattr(context, 'round_entry', None)
    if not isinstance(entry, dict):
        return ('unknown-model-batch',)
    from lib.tool_results.tool_round_identity import execution_batch_key, execution_llm_round
    if execution_llm_round(entry) is None:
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
        previous = {key: value for key, value in previous.items() if key != 'beforeBatch'}
    snapshot = {'scope': dict(scope), 'revision': _revision(board), 'board': deepcopy(board)}
    if batch is not None:
        snapshot['batch'] = batch
        snapshot['beforeBatch'] = previous
    task['_coordinatorBoardRead'] = snapshot


def _revision(board):
    return board['revision'] if board is not None else 0


def check_replacement_removals(snapshot, request):
    """An omitted row is removed only when its title was explicitly named."""
    _rb.invoke('progress', 'check_replacement_removals',
        snapshot={'board': snapshot.get('board')} if isinstance(snapshot, dict) else None, request=request,
    )


def check_checklist_removals(snapshot, todos):
    """A checklist cannot implicitly remove unfinished or completed board rows."""
    _rb.invoke('progress', 'check_checklist_removals',
        snapshot={'board': snapshot.get('board')} if isinstance(snapshot, dict) else None, todos=list(todos),
    )


def _check_patch(before, current, request):
    _rb.invoke('progress', 'check_board_patch_conflict', before=before, current=current, request=request)


def guard_board_build(build, *, request=None, replacement=False, observed=_UNOBSERVED):
    """Rebuild a CAS candidate only when the concurrent change preserves intent."""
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
