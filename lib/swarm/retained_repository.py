"""Durable, owner-scoped identities for reusable Swarm workers (Rust-backed keying)."""

from __future__ import annotations

from collections.abc import Mapping
import uuid

from lib.conversations.project_identity import normalize_project_path
from lib.identity import require_user_id
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op

logger = get_logger(__name__)
_msgs = _rust_op("messages")

NAMESPACE = 'swarm.retained_agent.v1'
INDEX_NAMESPACE = 'swarm.retained_agent_roster.v1'
_ROSTER_PAGE_ROWS = 1000


class RetainedAgentError(RuntimeError):
    """A reusable worker cannot be safely read or changed."""


class _RosterProjectionConflict(RetainedAgentError):
    """Only the reconstructible roster exhausted its bounded CAS attempts."""


def scope_for(*, project_path: str = '', conversation_id: str = '',
              requested: str = '') -> str:
    """Return a stable, opaque scope without exposing project paths in keys."""
    norm_project = normalize_project_path(project_path) if project_path else ''
    res = _msgs(
        "retained_scope_for",
        normalized_project_path=norm_project,
        conversation_id=str(conversation_id or ''),
        requested=str(requested or ''),
    )
    if not res.get("ok"):
        raise RetainedAgentError(res.get("message") or 'Invalid scope')
    return res["scope"]


class RetainedAgentRepository:
    """CAS repository; every method requires the explicit owner at creation."""

    def __init__(self, user_id: int, *, tenant_id: str = '', client=None,
                 task: dict | None = None, cancellable: bool = True):
        self.user_id = require_user_id(user_id, context='retained agent owner')
        self.tenant_id = str(tenant_id or '')
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self._client = client
        self._task = task
        self._cancellable = cancellable

    def _query(self, operation, payload):
        if self._task is None:
            return self._client().query(operation, payload)
        from lib.tasks_pkg.persistence_wait import wait_for_persistence
        return wait_for_persistence(self._task,
            lambda: self._client().query(operation, payload), label=operation,
            cancellable=self._cancellable)

    def _command(self, operation, payload, command_id):
        if self._task is None:
            return self._client(write=True).command(operation, payload, command_id)
        from lib.tasks_pkg.persistence_wait import wait_for_persistence
        return wait_for_persistence(self._task,
            lambda: self._client(write=True).command(operation, payload, command_id),
            label=operation, cancellable=self._cancellable)

    def _prefix(self, scope: str) -> str:
        res = _msgs(
            "retained_prefix",
            user_id=self.user_id,
            tenant_id=self.tenant_id,
            scope=scope if isinstance(scope, str) else "",
        )
        if not res.get("ok"):
            raise RetainedAgentError(res.get("message") or 'Invalid retained agent scope')
        return res["prefix"]

    def _key(self, scope: str, agent_id: str) -> str:
        res = _msgs(
            "retained_key",
            user_id=self.user_id,
            tenant_id=self.tenant_id,
            scope=scope if isinstance(scope, str) else "",
            agent_id=str(agent_id),
        )
        if not res.get("ok"):
            raise RetainedAgentError(res.get("message") or 'Invalid agent ID')
        return res["key"]

    def get(self, scope: str, agent_id: str) -> tuple[dict, int] | None:
        row = self._query('record.get', {
            'namespace': NAMESPACE, 'key': self._key(scope, agent_id),
        })
        if not isinstance(row, dict):
            return None
        res = _msgs(
            "retained_validate_record",
            row=row, user_id=self.user_id, tenant_id=self.tenant_id,
            scope=scope, agent_id=agent_id,
        )
        if not res.get("ok"):
            raise RetainedAgentError(res.get("message") or 'Retained agent ownership record is invalid')
        data = res["data"]
        return data["value"], int(data["version"])

    def _rows(self, scope: str, namespace: str, *, include_value=True):
        after = ''
        prefix = self._prefix(scope)
        while True:
            payload = {'namespace': namespace, 'prefix': prefix,
                       'limit': _ROSTER_PAGE_ROWS, 'include_value': include_value}
            if after:
                payload['after_key'] = after
            rows = self._query('record.list', payload)
            chk = _msgs(
                "retained_validate_list_page",
                rows=rows, prefix=prefix, after=after, page_limit=_ROSTER_PAGE_ROWS,
            )
            if not chk.get("ok"):
                raise RetainedAgentError(chk.get("message") or 'Retained agent roster is unavailable')
            if not rows:
                return
            after = chk["after"]
            yield from rows

    def _validate_index(self, scope: str, row: dict) -> dict:
        res = _msgs(
            "retained_validate_index_row",
            row=row, user_id=self.user_id, tenant_id=self.tenant_id, scope=scope,
        )
        if not res.get("ok"):
            raise RetainedAgentError(res.get("message") or 'Retained agent roster contains invalid ownership/version')
        return res["value"]

    @staticmethod
    def _roster_value(value: dict, source_version: int) -> dict:
        return _msgs("retained_roster_value", value=value, source_version=int(source_version))

    def list(self, scope: str) -> list[dict]:
        from lib.storage.errors import StorageError
        result = []
        cached_rows = iter(self._rows(scope, INDEX_NAMESPACE))
        cached = next(cached_rows, None)
        for header in self._rows(scope, NAMESPACE, include_value=False):
            while cached is not None and cached['key'] < header['key']:
                self._validate_index(scope, cached)
                cached = next(cached_rows, None)
            indexed = None
            if cached is not None and cached['key'] == header['key']:
                indexed = self._validate_index(scope, cached)
                cached = next(cached_rows, None)
            if indexed is not None and indexed['source_version'] == header['version']:
                result.append(indexed)
                continue
            agent_id = header['key'][len(self._prefix(scope)):]
            found = self.get(scope, agent_id)
            if found is None:
                continue
            value, version = found
            if version < header['version']:
                raise RetainedAgentError('Retained agent authority version regressed')
            result.append(self._roster_value(value, version))
            try:
                self._sync_index(scope, agent_id, value, version)
            except (StorageError, _RosterProjectionConflict):
                logger.warning('Retained roster projection repair unavailable')
        return result

    def _sync_index(self, scope: str, agent_id: str, value: dict,
                    source_version: int) -> None:
        from lib.storage.errors import StorageError
        key = self._key(scope, agent_id)
        indexed = self._roster_value(value, source_version)
        for _ in range(4):
            row = self._query('record.get', {
                'namespace': INDEX_NAMESPACE, 'key': key,
            })
            current = row.get('value') if isinstance(row, dict) else None
            if (isinstance(current, dict)
                    and int(current.get('source_version') or 0) >= source_version):
                return
            expected = int(row['version']) if isinstance(row, dict) else 0
            try:
                self._command('record.put', {
                    'namespace': INDEX_NAMESPACE, 'key': key,
                    'value': indexed, 'expected_version': expected,
                }, f'retained-agent-roster:{uuid.uuid4().hex}')
                return
            except StorageError as error:
                if (error.code != 'database_conflict'
                        and (error.request_not_dispatched or not error.retryable)):
                    raise
        raise _RosterProjectionConflict('Agent roster changed concurrently')

    def create(self, scope: str, *, role: str, name: str,
               messages: list | None = None, last_result: str = '',
               last_status: str = '') -> dict:
        from lib.timeutil import now_ms
        agent_id = str(uuid.uuid4())
        res = _msgs(
            "retained_build_new_record",
            agent_id=agent_id, user_id=self.user_id, tenant_id=self.tenant_id,
            scope=scope, role=role, name=name, messages=list(messages or []),
            last_result=str(last_result or ''), last_status=str(last_status or ''),
            now_ms=int(now_ms()),
        )
        if not res.get("ok"):
            raise RetainedAgentError(res.get("message") or 'Invalid retained agent')
        value = res["value"]
        receipt = self._put(scope, agent_id, value, expected=0)
        self._sync_index(scope, agent_id, value, int(receipt['version']))
        return value

    def _put(self, scope: str, agent_id: str, value: dict, *, expected: int) -> dict:
        from lib.storage.errors import StorageError
        payload = {
            'namespace': NAMESPACE, 'key': self._key(scope, agent_id),
            'value': value, 'expected_version': expected,
        }
        try:
            return self._command(
                'record.put', payload, f'retained-agent:{uuid.uuid4().hex}')
        except StorageError as error:
            if error.code == 'database_conflict' or error.request_not_dispatched:
                raise
            row = self._query('record.get', {
                'namespace': NAMESPACE, 'key': payload['key'],
            })
            if (isinstance(row, dict) and row.get('value') == value
                    and row.get('version') == expected + 1):
                return {'version': expected + 1}
            raise

    def change(self, scope: str, agent_id: str, transform) -> dict:
        from lib.storage.errors import StorageError
        for _ in range(4):
            found = self.get(scope, agent_id)
            if found is None:
                raise RetainedAgentError('Agent not found in this scope')
            value, version = found
            updated = transform(dict(value))
            if not isinstance(updated, Mapping):
                raise RetainedAgentError('Agent state transition is invalid')
            updated = dict(updated)
            from lib.timeutil import now_ms
            updated['updated_at'] = now_ms()
            try:
                receipt = self._put(scope, agent_id, updated, expected=version)
                self._sync_index(scope, agent_id, updated, int(receipt['version']))
                return updated
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise
        raise RetainedAgentError('Agent changed concurrently; retry the operation')

    def delete(self, scope: str, agent_id: str) -> None:
        from lib.storage.errors import StorageError
        found = self.get(scope, agent_id)
        if found is None:
            raise RetainedAgentError('Agent not found in this scope')
        value, version = found
        if value['state'] == 'busy':
            raise RetainedAgentError('Wait for the agent to finish before deleting it')
        key = self._key(scope, agent_id)
        try:
            self._client(write=True).command('record.delete', {
                'namespace': NAMESPACE, 'key': key,
                'expected_version': version,
            }, f'retained-agent-delete:{uuid.uuid4().hex}')
        except StorageError as error:
            if error.request_not_dispatched or self.get(scope, agent_id) is not None:
                raise
        index_row = self._query('record.get', {
            'namespace': INDEX_NAMESPACE, 'key': key,
        })
        if not isinstance(index_row, dict):
            return
        try:
            self._client(write=True).command('record.delete', {
                'namespace': INDEX_NAMESPACE, 'key': key,
                'expected_version': int(index_row['version']),
            }, f'retained-agent-roster-delete:{uuid.uuid4().hex}')
        except StorageError as error:
            if error.request_not_dispatched:
                raise
            remaining = self._client().query('record.get', {
                'namespace': INDEX_NAMESPACE, 'key': key,
            })
            if isinstance(remaining, dict):
                raise


__all__ = [
    'RetainedAgentError', 'RetainedAgentRepository', 'scope_for',
]
