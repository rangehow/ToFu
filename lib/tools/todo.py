"""Codex-style full progress snapshots for ``todo_write`` (pure-Rust backed)."""

from __future__ import annotations

import copy
import json as json
import threading

from lib.tools import _rust_bridge as _bridge

VALID_STATUSES = ('pending', 'in_progress', 'blocked', 'completed')
TODO_STATE_VERSION = 3
TODO_MAX_ITEMS = 24
TODO_MAX_CONTENT_CHARS = 512
TODO_MAX_EXPLANATION_CHARS = 2048
TODO_MAX_RESTORED_ITEMS = 144
TODO_LIST_COMMANDS = ('create', 'complete', 'load', 'add', 'remove', 'lookup')

TODO_WRITE_TOOL = {
    'type': 'function',
    'function': {
        'name': 'todo_write',
        'description': (
            'Update the plan for nontrivial work. Send the FULL current todo list '
            'each time; the same call creates, updates, or replaces the plan. '
            'An empty list clears it. No prior plan is required. '
            'At most one item may be in_progress. Optionally explain a plan change. '
            'Todo status records progress, not proof of task success.'
        ),
        'parameters': {
            'type': 'object',
            'properties': {
                'explanation': {
                    'type': 'string',
                    'maxLength': TODO_MAX_EXPLANATION_CHARS,
                    'description': 'Optional explanation of this update.',
                },
                'todos': {
                    'type': 'array',
                    'maxItems': TODO_MAX_ITEMS,
                    'description': 'Full current plan, not a patch.',
                    'items': {
                        'type': 'object',
                        'properties': {
                            'content': {
                                'type': 'string', 'minLength': 1,
                                'maxLength': TODO_MAX_CONTENT_CHARS,
                                'description': 'A concise actionable step.',
                            },
                            'status': {'type': 'string', 'enum': list(VALID_STATUSES)},
                        },
                        'required': ['content', 'status'],
                    },
                },
            },
            'required': ['todos'],
        },
    },
}


def _normalize_todos(raw, *, restoring: bool = False, board_projection: bool = False) -> list[dict]:
    return list(
        _bridge.call(
            'normalize_todos',
            {
                'raw': raw,
                'restoring': bool(restoring),
                'board_projection': bool(board_projection),
            },
            sanitize=True,
        )
    )


def incomplete_todos(todos) -> list[dict]:
    """Return unfinished progress rows, without imposing continuation policy."""
    return list(_bridge.call('incomplete_todos', {'todos': todos}, sanitize=True))


def render_todo_list(todos) -> str:
    """Render flat progress; no hidden identities or lifecycle instructions."""
    return str(_bridge.call('render_todo_list', {'todos': todos}, sanitize=True))


def _empty_state() -> dict:
    return {'version': TODO_STATE_VERSION, 'todos': [], 'update_count': 0, 'explanation': ''}


def _normalise_state(raw, legacy_todos=None) -> dict:
    return dict(
        _bridge.call(
            'normalise_todo_state',
            {'raw': raw, 'legacy_todos': legacy_todos},
            sanitize=True,
        )
    )


def board_todo_state(state, todos, explanation, *, binding_revision, revision):
    """Project a committed board into the recoverable UI checklist."""
    return dict(
        _bridge.call(
            'board_todo_state',
            {
                'state': state,
                'todos': todos,
                'explanation': explanation,
                'binding_revision': binding_revision,
                'revision': revision,
            },
            sanitize=True,
        )
    )


def public_todo_state(raw) -> dict:
    """Return the detached flat checkpoint, never a revision/history stack."""
    return _normalise_state(raw)


def todo_state_from_task(task: dict | None) -> dict:
    task = task or {}
    return _normalise_state(task.get('_todoState'), task.get('_todos'))


def _outcome(state: dict, *, reason: str = '', no_op: bool = False) -> dict:
    return {'state': state, 'todos': copy.deepcopy(state['todos']),
            'rejected': bool(reason), 'no_op': no_op, 'reason': reason}


def _todo_list_command_name(args: dict) -> str:
    return str(_bridge.call('todo_list_command_name', {'args': args if isinstance(args, dict) else {}}, sanitize=True))


def apply_todo_operation(current_state: dict | None, fn_args: dict | None) -> dict:
    """Accept a full snapshot with no lifecycle preconditions; reject bad input."""
    return dict(
        _bridge.call(
            'apply_todo_operation',
            {'current_state': current_state, 'fn_args': fn_args},
            sanitize=True,
        )
    )


def render_todo_snapshot(state: dict, *, explanation_label: str = 'Explanation') -> str:
    """Render model context; a canonical board is recoverable without echoing every row."""
    return str(
        _bridge.call(
            'render_todo_snapshot',
            {'state': state, 'explanation_label': str(explanation_label)},
            sanitize=True,
        )
    )


def _result_text(outcome: dict) -> str:
    return str(_bridge.call('todo_result_text', {'outcome': outcome}, sanitize=True))


def apply_todo_write(fn_args: dict) -> tuple[list[dict], str]:
    outcome = apply_todo_operation(None, fn_args)
    return outcome['todos'], _result_text(outcome)


def todo_lock(task: dict):
    """The task's progress lock: accepted plans, and the owner they publish to, change in order."""
    lock = task.get('_todo_lock')
    if lock is None:
        lock = task.setdefault('_todo_lock', threading.RLock())
    return lock


def apply_todo_write_to_task(task: dict, fn_args: dict | None, *,
                             publish=None) -> tuple[list[dict], str, dict]:
    """Validate before atomically replacing accepted progress and its mirror."""
    with todo_lock(task):
        before = todo_state_from_task(task)
        outcome = apply_todo_operation(before, fn_args)
        passive = (isinstance(fn_args, dict) and _todo_list_command_name(fn_args) in ('load', 'lookup')
                   and ('todos' not in fn_args or fn_args.get('_todo_list_command')))
        if publish is not None and not outcome['rejected'] and not passive:
            try:
                publication = publish(copy.deepcopy(outcome['state']))
                projected = publication.pop('projectedState', None)
                if projected is not None:
                    outcome = _outcome(projected, no_op=projected == before)
                outcome['publication'] = publication
            except ValueError as exc:
                if getattr(exc, 'execution_started', False) is not False:
                    raise
                outcome = _outcome(before, reason=str(exc))
        if not outcome['rejected']:
            task['_todoState'] = copy.deepcopy(outcome['state'])
            task['_todos'] = copy.deepcopy(outcome['todos'])
    return outcome['todos'], _result_text(outcome), outcome


def adopt_todo_projection(task: dict, todos, explanation: str, *, binding_revision, revision) -> dict:
    """Adopt the committed board as this task's recoverable checklist."""
    with todo_lock(task):
        state = board_todo_state(todo_state_from_task(task), todos, explanation,
                                 binding_revision=binding_revision, revision=revision)
        task['_todoState'] = copy.deepcopy(state)
        task['_todos'] = copy.deepcopy(state['todos'])
    return state


def compact_todo_rounds_for_replay(rounds: list[dict] | None) -> list[dict]:
    """Retain latest accepted snapshot and latest receipt, not the entire audit."""
    return list(_bridge.call('compact_todo_rounds_for_replay', {'rounds': list(rounds or ())}, sanitize=True))
