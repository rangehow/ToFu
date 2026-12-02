"""My Day goals: owner goals, items, and progress estimate (pure-Rust domain logic)."""
from __future__ import annotations

from collections.abc import Callable, Mapping
from copy import deepcopy
import time
import uuid

from lib.billing import _rust_bridge
from lib.identity import require_user_id
from lib.storage.errors import StorageError

from .contract import CAS_ATTEMPTS, NAMESPACE, validate

_LIST_PAGE = 1000


class GoalNotFound(LookupError):
    """No goal with this ID belongs to the owner."""


def normalized_text(text: str) -> str:
    """Identity of an item text: lowercase without whitespace or punctuation."""
    return _rust_bridge.call('myday_normalized_text', {'text': text})


def agent_item_id(goal_id: str, text: str) -> str:
    return _rust_bridge.call('myday_agent_item_id', {'goal_id': goal_id, 'text': text})


def evidence_item_id(assignment_id: str) -> str:
    return _rust_bridge.call('myday_evidence_item_id', {'assignment_id': assignment_id})


def merge_suggestions(goal: dict, texts, *, now_ms: int) -> dict | None:
    """The goal after one regeneration proposed ``texts``; None when nothing changes."""
    return _rust_bridge.call(
        'myday_merge_suggestions',
        {'goal': goal, 'texts': list(texts), 'now_ms': now_ms},
        sanitize=True,
    )


class GoalStore:
    """Owner-scoped goal records over the portable record CAS."""

    def __init__(self, owner: int, *, client=None, clock: Callable[[], float] = time.time):
        self.owner = require_user_id(owner, context='My Day goals')
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.clock = clock
        self.prefix = f'{self.owner}:'

    def _now(self) -> int:
        return int(self.clock() * 1000)

    def _key(self, goal_id: str) -> str:
        return _rust_bridge.call('myday_goal_check_key', {'goal_id': goal_id, 'prefix': self.prefix}, sanitize=True)

    def _row(self, goal_id: str) -> dict:
        row = self.client().query('record.get', {'namespace': NAMESPACE, 'key': self._key(goal_id)})
        return _rust_bridge.call('myday_goal_validate_row', {'row': row, 'owner': self.owner}, sanitize=True)

    def _put(self, goal_id: str, value: dict, version: int) -> None:
        self.client(write=True).command('record.put', {
            'namespace': NAMESPACE, 'key': self._key(goal_id), 'value': value,
            'expected_version': version}, 'myday-goal:' + uuid.uuid4().hex)

    def read(self, goal_id: str) -> dict:
        return deepcopy(self._row(goal_id)['value'])

    def list(self) -> list[dict]:
        """Every goal of the owner (active and archived), oldest first."""
        goals, after = [], ''
        while True:
            rows = self.client().query('record.list', {
                'namespace': NAMESPACE, 'prefix': self.prefix, 'after_key': after, 'limit': _LIST_PAGE})
            checked = _rust_bridge.call('myday_goal_validate_page', {
                'rows': rows, 'prefix': self.prefix, 'after': after,
                'owner': self.owner, 'limit': _LIST_PAGE,
            }, sanitize=True)
            goals.extend(checked['goals'])
            after = checked['next_after']
            if checked['done']:
                return sorted(goals, key=lambda goal: (goal['createdAt'], goal['id']))

    def create(self, text: str) -> dict:
        goal = _rust_bridge.call('myday_goal_create', {
            'owner': self.owner, 'goal_id': 'g-' + uuid.uuid4().hex[:16],
            'text': text, 'now_ms': self._now(),
        }, sanitize=True)
        self._put(goal['id'], goal, 0)
        return deepcopy(goal)

    def update(self, goal_id: str, mutate: Callable[[dict], dict | None]) -> dict:
        for _ in range(CAS_ATTEMPTS):
            row = self._row(goal_id)
            changed = mutate(deepcopy(row['value']))
            if changed is None:
                return deepcopy(row['value'])
            changed = deepcopy(changed)
            changed['updatedAt'] = max(self._now(), row['value']['updatedAt'])
            validate(changed, 'goal')
            if changed['id'] != goal_id or changed['owner'] != self.owner:
                raise ValueError('A goal command cannot change the goal identity')
            try:
                self._put(goal_id, changed, row['version'])
            except StorageError as error:
                if error.code != 'database_conflict' and not error.retryable:
                    raise
                continue
            return changed
        raise StorageError('database_conflict', 'The goal changed concurrently; send the command again')

    def edit_goal(self, goal_id: str, *, text: str | None = None, state: str | None = None) -> dict:
        if text is None and state is None:
            raise ValueError('Nothing to change')
        return self.update(goal_id, lambda g: _rust_bridge.call('myday_goal_mutate_edit', {
            'goal': g, 'text': text, 'state': state, 'now_ms': self._now(),
        }, sanitize=True))

    def add_item(self, goal_id: str, text: str) -> dict:
        return self.update(goal_id, lambda g: _rust_bridge.call('myday_goal_mutate_add_item', {
            'goal': g, 'item_id': 'i-' + uuid.uuid4().hex[:16], 'text': text, 'now_ms': self._now(),
        }, sanitize=True))

    def update_item(self, goal_id: str, item_id: str, *, status: str | None = None,
                    text: str | None = None, proposal: str | None = None,
                    follow_evidence: bool = False, evidence: Mapping | None = None) -> dict:
        return self.update(goal_id, lambda g: _rust_bridge.call('myday_goal_mutate_update_item', {
            'goal': g, 'item_id': item_id, 'status': status, 'text': text,
            'proposal': proposal, 'follow_evidence': follow_evidence,
            'evidence': dict(evidence) if evidence is not None else None, 'now_ms': self._now(),
        }, sanitize=True))

    def remove_item(self, goal_id: str, item_id: str) -> dict:
        return self.update(goal_id, lambda g: _rust_bridge.call('myday_goal_mutate_remove_item', {
            'goal': g, 'item_id': item_id,
        }))

    def decide_suggestions(self, goal_id: str, decision: str) -> dict:
        if decision not in ('accept', 'dismiss'):
            raise ValueError('decision must be accept or dismiss')
        return self.update(goal_id, lambda g: _rust_bridge.call('myday_goal_mutate_decide_suggestions', {
            'goal': g, 'decision': decision,
        }))

    def link(self, goal_id: str, link: Mapping) -> dict:
        return self.update(goal_id, lambda g: _rust_bridge.call('myday_goal_mutate_link', {
            'goal': g, 'link': dict(link), 'now_ms': self._now(),
        }, sanitize=True))

    def unlink(self, goal_id: str) -> dict:
        return self.update(goal_id, lambda g: _rust_bridge.call('myday_goal_mutate_unlink', {'goal': g}))

    def record_decomposition(self, goal_id: str, texts) -> dict:
        return self.update(goal_id, lambda g: _rust_bridge.call('myday_goal_mutate_record_decomposition', {
            'goal': g, 'texts': list(texts), 'now_ms': self._now(),
        }, sanitize=True))


def progress(items: list[dict], *, complete: bool = True) -> dict:
    return _rust_bridge.call('myday_goal_progress', {'items': items, 'complete': complete})


def goal_view(goal: dict, *, request: Mapping | None = None, decomposing: bool = False) -> dict:
    return _rust_bridge.call(
        'myday_goal_view',
        {'goal': goal, 'request': dict(request) if request is not None else None, 'decomposing': decomposing},
        sanitize=True,
    )


__all__ = ['GoalNotFound', 'GoalStore', 'agent_item_id', 'evidence_item_id', 'goal_view',
           'merge_suggestions', 'normalized_text', 'progress']
