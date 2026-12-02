"""The owner's opportunity registry and promised -> delivered ledger (Rust cutover)."""
from __future__ import annotations

from copy import deepcopy
from datetime import datetime
import uuid

from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id
from lib.storage.errors import StorageError

from ..contract import NAMESPACES, validate

NAMESPACE = NAMESPACES['portfolio']
TERMINAL = ('delivered', 'negative', 'dropped')
FROZEN = ('projectPath', 'title', 'problem', 'kind', 'source', 'evidence', 'value',
          'validation', 'approval', 'dependencies', 'killCondition', 'deadline', 'instructionId')


def digest(value) -> str:
    return str(_rust('router.portfolio.digest', {'value': value})['digest'])


def kill_triggered(condition: dict, metric_value) -> bool:
    """Whether the measured metric satisfies the falsifiable stop rule."""
    return bool(_rust('router.portfolio.kill_triggered', {
        'condition': condition, 'metric_value': metric_value,
    })['triggered'])


def _page_rows() -> int:
    from lib.project_dispatch.history import PAGE_ROWS
    return PAGE_ROWS


class RouterPortfolio:
    """Owner-scoped opportunity records (proposals, initiatives, ledger)."""

    def __init__(self, owner: int, *, client=None, clock=None):
        self.owner = require_user_id(owner, context='router portfolio')
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.clock = clock or (lambda: datetime.now())
        self.prefix = f'{self.owner}:'

    def _now(self) -> int:
        return int(self.clock().timestamp() * 1000)

    def _key(self, opportunity_id: str) -> str:
        return self.prefix + opportunity_id

    def _row(self, opportunity_id: str) -> dict | None:
        key = self._key(opportunity_id)
        row = self.client().query('record.get', {'namespace': NAMESPACE, 'key': key})
        if row is None:
            return None
        try:
            value = validate(row['value'], 'portfolioOpportunity')
            if value['owner'] != self.owner or type(row['version']) is not int or row['version'] < 1:
                raise ValueError('Portfolio record escaped its owner')
        except (KeyError, TypeError, ValueError) as error:
            raise StorageError('database_integrity', 'Invalid portfolio record') from error
        row['key'] = key
        return row

    def read(self, opportunity_id: str) -> dict:
        row = self._row(opportunity_id)
        if row is None:
            raise ValueError(f'Unknown opportunity {opportunity_id}')
        return deepcopy(row['value'])

    def state_of(self, opportunity_id: str) -> str | None:
        row = self._row(opportunity_id)
        return None if row is None else row['value']['state']

    def _put(self, key: str, value: dict, version: int, command: str) -> None:
        self.client(write=True).command('record.put', {
            'namespace': NAMESPACE, 'key': key, 'value': value, 'expected_version': version,
        }, command)

    def _transition(self, opportunity_id: str, change) -> dict:
        while True:
            row = self._row(opportunity_id)
            if row is None:
                raise ValueError(f'Unknown opportunity {opportunity_id}')
            value = change(deepcopy(row['value']))
            if value is None:
                return deepcopy(row['value'])
            value['updatedAt'] = self._now()
            try:
                self._put(row['key'], validate(value, 'portfolioOpportunity'), row['version'],
                          'portfolio:' + uuid.uuid4().hex)
                return value
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise

    def _rust_transition(self, opportunity_id: str, name: str, **params) -> dict:
        def change(current):
            res = _rust('router.portfolio.transition', {
                'transition': name, 'current': current, 'now_ms': self._now(), **params,
            })
            return None if res['noop'] else res['value']
        return self._transition(opportunity_id, change)

    def _list(self, prefix: str, cursor: str | None, limit: int) -> tuple[list[dict], str | None]:
        if cursor is not None and (not isinstance(cursor, str) or not cursor):
            raise ValueError('Invalid cursor')
        rows = self.client().query('record.list', {
            'namespace': NAMESPACE, 'prefix': prefix, 'after_key': prefix + cursor if cursor else '',
            'limit': limit + 1})
        if not isinstance(rows, list) or len(rows) > limit + 1:
            raise StorageError('database_integrity', 'Invalid portfolio page')
        values = []
        for row in rows[:limit]:
            key = row.get('key') if isinstance(row, dict) else None
            if not isinstance(key, str) or not key.startswith(prefix):
                raise StorageError('database_integrity', 'Portfolio page escaped its owner')
            try:
                value = validate(row['value'], 'portfolioOpportunity')
            except (KeyError, TypeError, ValueError) as error:
                raise StorageError('database_integrity', 'Invalid portfolio record') from error
            if value['owner'] != self.owner:
                raise StorageError('database_integrity', 'Portfolio record escaped its owner')
            values.append((key[len(prefix):], value))
        next_cursor = values[-1][0] if len(rows) > limit else None
        return values, next_cursor

    def open(self) -> list[dict]:
        values, cursor = self._list(self.prefix, None, _page_rows())
        while cursor is not None:
            page, cursor = self._list(self.prefix, cursor, _page_rows())
            values.extend(page)
        return [value for _, value in values if value['state'] not in TERMINAL]

    def page_closed(self, *, cursor: str | None = None) -> dict:
        values, next_cursor = self._list(self.prefix, cursor, _page_rows())
        return {'closed': [value for _, value in values if value['state'] in TERMINAL],
                'closed_cursor': next_cursor}

    def propose(self, arguments: dict) -> dict:
        value = self._build(arguments)
        opportunity_id = 'po-' + digest([self.owner, arguments['idempotency_key']])[:32]
        now = self._now()
        value.update({'version': 1, 'owner': self.owner, 'opportunityId': opportunity_id,
                      'state': 'proposed', 'createdAt': now, 'updatedAt': now,
                      'initiative': None, 'outcome': None, 'deferral': None, 'startAttempt': 0})
        existing = self._row(opportunity_id)
        if existing is None:
            try:
                self._put(self._key(opportunity_id), validate(value, 'portfolioOpportunity'), 0,
                          'portfolio:' + digest(opportunity_id))
                return value
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise
                existing = self._row(opportunity_id)
                if existing is None:
                    raise
        if not _rust('router.portfolio.check_frozen_match', {
            'existing': existing['value'], 'candidate': value,
        })['matches']:
            raise ValueError('idempotency_key was reused for a different opportunity')
        return deepcopy(existing['value'])

    def revise(self, arguments: dict) -> dict:
        value = self._build(arguments, opportunity_id=arguments['opportunity_id'])
        current = self.read(arguments['opportunity_id'])
        if current['state'] != 'proposed':
            raise ValueError('Only a proposed opportunity can be revised; a started initiative is measured, not rewritten')
        value.update({'version': 1, 'owner': self.owner, 'opportunityId': arguments['opportunity_id'],
                      'state': 'proposed', 'createdAt': current['createdAt'], 'initiative': None,
                      'outcome': current['outcome'], 'deferral': None,
                      'startAttempt': current['startAttempt']})
        return self._transition(arguments['opportunity_id'], lambda _: value)

    def _build(self, arguments: dict, *, opportunity_id: str | None = None) -> dict:
        from lib.router.forwarding import _target_project
        project = _target_project({'project_path': '', 'user_id': self.owner}, arguments['project_path'])
        return _rust('router.portfolio.build_opportunity', {
            'arguments': arguments, 'project_path': project,
        })['opportunity']

    def approve(self, opportunity_id: str, *, source_turn: dict) -> dict:
        from lib.turn_initiation import require_human_turn
        require_human_turn(source_turn)
        turn_id = source_turn.get('turnId')
        if not isinstance(turn_id, str) or not turn_id:
            raise ValueError('The approving message has no Turn ID')
        if self.read(opportunity_id)['state'] != 'proposed':
            raise ValueError('Only a proposed opportunity can be approved')
        return self._rust_transition(opportunity_id, 'approve', turn_id=turn_id)

    def begin(self, opportunity_id: str, *, started_by: str, review_id: str | None,
              admission: dict) -> dict:
        return self._rust_transition(
            opportunity_id, 'begin', started_by=started_by, review_id=review_id, admission=admission)

    def dispatched(self, opportunity_id: str, *, command_id: str, disposition: str,
                   request: dict | None) -> dict:
        return self._rust_transition(
            opportunity_id, 'dispatched', command_id=command_id, disposition=disposition, request=request)

    def release(self, opportunity_id: str, *, deferral: dict) -> dict:
        return self._rust_transition(opportunity_id, 'release', deferral=deferral)

    def defer(self, opportunity_id: str, *, deferral: dict) -> dict:
        return self._rust_transition(opportunity_id, 'defer', deferral=deferral)

    def settle(self, opportunity_id: str, arguments: dict) -> dict:
        return self._rust_transition(opportunity_id, 'settle', outcome=arguments['outcome'])

    def close(self, opportunity_id: str, *, verdict: str, reason: str, note: str = '',
              evidence: list[str] | None = None) -> dict:
        return self._rust_transition(
            opportunity_id, 'close', verdict=verdict, reason=reason, note=note, evidence=evidence or [])

    def close_expired(self) -> list[dict]:
        actions = _rust('router.portfolio.select_expired', {
            'opportunities': self.open(), 'now_ms': self._now(),
        })['actions']
        return [self.close(a['opportunity_id'], verdict=a['verdict'], reason=a['reason'], note=a['note'])
                for a in actions]


__all__ = ['NAMESPACE', 'RouterPortfolio', 'TERMINAL', 'kill_triggered', 'digest']
