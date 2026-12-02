"""Standing instructions: owner text frozen from a genuine human Turn (Rust cutover)."""
from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy
import time
import uuid

from lib.agent_core.storage_errors import StorageError
from lib.channels._rust_bridge import call as _rust
from lib.identity import require_user_id

from .contract import NAMESPACES, validate


def _digest(value) -> str:
    return str(_rust('router.misc.instructions.digest', {'value': value})['digest'])


def authored_text(turn: Mapping) -> str:
    """The owner's own words of a human Turn: the original before any input translation."""
    return str(_rust('router.misc.instructions.authored_text', {
        'turn': dict(turn) if isinstance(turn, Mapping) else {},
    })['text'])


def _page_rows() -> int:
    from lib.project_dispatch.history import PAGE_ROWS
    return PAGE_ROWS


class RouterInstructions:
    """Owner-scoped instruction and application records."""

    def __init__(self, owner: int, *, client=None):
        self.owner = require_user_id(owner, context='router instructions')
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.prefix = f'{self.owner}:'

    def _row(self, namespace: str, key: str, definition: str):
        row = self.client().query('record.get', {'namespace': namespace, 'key': key})
        if row is None:
            return None
        try:
            value = validate(row['value'], definition)
            if value['owner'] != self.owner or type(row['version']) is not int or row['version'] < 1:
                raise ValueError('Router record escaped its owner')
        except (KeyError, TypeError, ValueError) as error:
            raise StorageError('database_integrity', 'Invalid router instruction record') from error
        return row

    def _put(self, namespace: str, key: str, value: dict, version: int, command: str):
        self.client(write=True).command('record.put', {
            'namespace': namespace, 'key': key, 'value': value, 'expected_version': version,
        }, command)

    def _key(self, instruction_id: str) -> str:
        if not isinstance(instruction_id, str) or not instruction_id.strip() or len(instruction_id) > 256:
            raise ValueError('instruction_id is required')
        return self.prefix + instruction_id

    def read(self, instruction_id: str) -> dict:
        row = self._row(NAMESPACES['instructions'], self._key(instruction_id), 'instruction')
        if row is None:
            raise ValueError('Unknown standing instruction')
        return deepcopy(row['value'])

    def create(self, *, router_conversation_id: str, source_turn: Mapping, label: str,
               project_path: str | None, thread: str | None, idempotency_key: str) -> dict:
        source_turn_id = source_turn.get('turnId')
        instruction_id = 'ri-' + _digest([self.owner, router_conversation_id, source_turn_id,
                                          idempotency_key])[:32]
        value = validate({
            'version': 1, 'owner': self.owner, 'instructionId': instruction_id, 'state': 'active',
            'routerConversationId': router_conversation_id, 'sourceTurnId': source_turn_id,
            'sourceProjectionRevision': source_turn.get('projectionRevision'),
            'text': authored_text(source_turn), 'label': label, 'projectPath': project_path,
            'thread': thread, 'createdAt': int(time.time() * 1000), 'cancelledAt': None,
        }, 'instruction')
        key = self._key(instruction_id)
        existing = self._row(NAMESPACES['instructions'], key, 'instruction')
        if existing is None:
            try:
                self._put(NAMESPACES['instructions'], key, value, 0,
                          'router-instruction:' + _digest([key, value['createdAt']]))
                return value
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise
                existing = self._row(NAMESPACES['instructions'], key, 'instruction')
                if existing is None:
                    raise
        if not _rust('router.misc.instructions.frozen_match', {
            'existing': existing['value'], 'candidate': value,
        })['matches']:
            raise ValueError('idempotency_key was reused for a different instruction')
        return deepcopy(existing['value'])

    def _transition(self, instruction_id: str, command: str) -> dict:
        key = self._key(instruction_id)
        while True:
            row = self._row(NAMESPACES['instructions'], key, 'instruction')
            if row is None:
                raise ValueError('Unknown standing instruction')
            res = _rust('router.misc.instructions.transition', {
                'op': command, 'current': row['value'], 'now_ms': int(time.time() * 1000),
            })
            if res['noop']:
                return deepcopy(row['value'])
            value = res['value']
            try:
                self._put(NAMESPACES['instructions'], key, validate(value, 'instruction'),
                          row['version'], f'router-instruction-{command}:' + uuid.uuid4().hex)
                return value
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise

    def cancel(self, instruction_id: str) -> dict:
        return self._transition(instruction_id, 'cancel')

    def pause(self, instruction_id: str) -> dict:
        return self._transition(instruction_id, 'pause')

    def resume(self, instruction_id: str) -> dict:
        return self._transition(instruction_id, 'resume')

    def _list(self, namespace: str, prefix: str, cursor: str | None, definition: str):
        if cursor is not None and (not isinstance(cursor, str) or not cursor):
            raise ValueError('Invalid cursor')
        limit = _page_rows()
        rows = self.client().query('record.list', {
            'namespace': namespace, 'prefix': prefix,
            'after_key': prefix + cursor if cursor else '', 'limit': limit + 1})
        if not isinstance(rows, list) or len(rows) > limit + 1:
            raise StorageError('database_integrity', 'Invalid router record page')
        values = []
        for row in rows[:limit]:
            key = row.get('key') if isinstance(row, Mapping) else None
            if not isinstance(key, str) or not key.startswith(prefix):
                raise StorageError('database_integrity', 'Router record page escaped its owner')
            try:
                value = validate(row['value'], definition)
            except (KeyError, TypeError, ValueError) as error:
                raise StorageError('database_integrity', 'Invalid router record') from error
            if value['owner'] != self.owner:
                raise StorageError('database_integrity', 'Router record escaped its owner')
            values.append((key[len(prefix):], value))
        next_cursor = values[-1][0] if len(rows) > limit else None
        return values, next_cursor

    def page(self, *, cursor: str | None = None, include_cancelled: bool = False) -> dict:
        values, next_cursor = self._list(NAMESPACES['instructions'], self.prefix, cursor, 'instruction')
        return {'instructions': [value for _, value in values
                                 if include_cancelled or value['state'] != 'cancelled'],
                'nextCursor': next_cursor}

    def record_application(self, application: dict) -> dict:
        application = validate(application, 'instructionApplication')
        if application['owner'] != self.owner:
            raise PermissionError('Application belongs to another owner')
        key = self._key(application['instructionId']) + ':' + application['applicationId']
        row = self._row(NAMESPACES['applications'], key, 'instructionApplication')
        if row is not None:
            return deepcopy(row['value'])
        try:
            self._put(NAMESPACES['applications'], key, application, 0,
                      'router-instruction-application:' + _digest(key))
        except StorageError as error:
            if error.code != 'database_conflict':
                raise
            row = self._row(NAMESPACES['applications'], key, 'instructionApplication')
            if row is None:
                raise
            return deepcopy(row['value'])
        return application

    def applications(self, instruction_id: str, *, cursor: str | None = None) -> dict:
        instruction = self.read(instruction_id)
        values, next_cursor = self._list(NAMESPACES['applications'],
                                         self._key(instruction_id) + ':', cursor,
                                         'instructionApplication')
        return validate({'instruction': instruction, 'applications': [value for _, value in values],
                         'nextCursor': next_cursor}, 'instructionDetail')


__all__ = ['RouterInstructions', 'authored_text']
