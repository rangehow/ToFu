"""Durable waits for an offline device (contracts/device_waits_v1.schema.json)."""
from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy
import json
from pathlib import Path
import time
import uuid

from lib.agent_core.storage_errors import StorageError
from lib.identity import require_user_id
from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)

CONTRACT = json.loads((Path(__file__).resolve().parents[2] / 'contracts' /
                       'device_waits_v1.schema.json').read_text(encoding='utf-8'))
NAMESPACES = CONTRACT['namespaces']
_RECORD_LIST_LIMIT = 1000

AWAIT_DEVICE_TOOL = {
    'type': 'function',
    'function': {
        'name': 'await_device',
        'description': (
            "Wait durably for one of the owner's devices to come back online, then continue this "
            'conversation. Use it when work must run on a device (desktop tools or a remote '
            'worktree) that is offline now: register the wait, tell the user what will happen, '
            'and end your turn. When the device reconnects, this conversation receives one '
            "nonhuman 'device online' notice and continues with the tools and approvals it "
            'already has; the wait then completes. Nothing is polled and there is no timeout; '
            'the owner can list or cancel waits in Settings → Devices. If the device is already '
            'online, nothing is registered: run its commands directly.'),
        'parameters': {
            'type': 'object',
            'additionalProperties': False,
            'required': list(CONTRACT['$defs']['awaitDeviceArguments']['required']),
            'properties': deepcopy(CONTRACT['$defs']['awaitDeviceArguments']['properties']),
        },
    },
}


class DeviceWaitNotFound(LookupError):
    """No wait with this ID belongs to the owner."""


def validate(value, name: str):
    _rust_call('desktop_waits_validate', {
        'name': name, 'value': sanitize_json(value, nonjson_as_null=False),
    })
    return value


def query_parameters(name: str) -> list[dict]:
    from lib.openapi import inline_schema_definition
    definition = inline_schema_definition(CONTRACT, name)
    return [{'name': key, 'in': 'query', 'required': key in definition['required'], 'schema': value}
            for key, value in definition['properties'].items()]


def _now_ms() -> int:
    return int(time.time() * 1000)


def _iso(seconds: float) -> str:
    return _rust_call('desktop_waits_iso', {'seconds': float(seconds)})


def device_key(kind: str, value: str) -> str:
    return _rust_call('desktop_waits_device_key', {'kind': kind, 'value': value})


def connection_device_keys(agent_id: str, name: str) -> list[str]:
    return _rust_call('desktop_waits_connection_device_keys', {
        'agent_id': agent_id, 'name': name,
    })


def wake_command_id(owner: int, wait_id: str) -> str:
    return _rust_call('desktop_waits_wake_command_id', {'owner': owner, 'wait_id': wait_id})


def wake_capture(config: Mapping | None) -> dict:
    from lib.desktop.remote import remote_worktree_binding
    from lib.scheduler._shared import CONTINUATION_TOOL_CHOICES, capture_continuation_policy
    cfg = dict(config or {})
    return _rust_call('desktop_waits_wake_capture', {
        'config': cfg,
        'remote': remote_worktree_binding(cfg),
        'continuation_tool_choices': list(CONTINUATION_TOOL_CHOICES),
        'captured_policy': capture_continuation_policy(cfg),
    }, sanitize=True)


def render_notice(record: Mapping, connection: Mapping) -> str:
    return _rust_call('desktop_waits_render_notice', {
        'record': dict(record), 'connection': dict(connection),
    }, sanitize=True)


def public_view(record: Mapping) -> dict:
    return _rust_call('desktop_waits_public_view', {
        'record': sanitize_json(record, nonjson_as_null=False),
    })


def _page_rows() -> int:
    from lib.project_dispatch.history import PAGE_ROWS
    return PAGE_ROWS


class DeviceWaits:
    """Owner-scoped wait records and their pending index."""

    def __init__(self, owner: int, *, client=None):
        self.owner = require_user_id(owner, context='device waits')
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.prefix = f'{self.owner}:'

    def _checked(self, row, definition):
        try:
            return _rust_call('desktop_waits_checked_row', {
                'owner': self.owner, 'definition': definition,
                'row': sanitize_json(row, nonjson_as_null=False),
            })
        except (KeyError, TypeError, ValueError) as error:
            raise StorageError('database_integrity', 'Invalid device wait record') from error

    def _get(self, namespace: str, key: str, definition: str):
        row = self.client().query('record.get', {'namespace': namespace, 'key': key})
        return None if row is None else self._checked(row, definition)

    def _put(self, namespace: str, key: str, value: dict, version: int) -> int:
        receipt = self.client(write=True).command('record.put', {
            'namespace': namespace, 'key': key, 'value': value, 'expected_version': version,
        }, 'device-wait:' + uuid.uuid4().hex)
        return int((receipt or {}).get('version') or version + 1)

    def _delete_pointer(self, key: str, version: int) -> None:
        try:
            self.client(write=True).command('record.delete', {
                'namespace': NAMESPACES['pending'], 'key': key, 'expected_version': version,
            }, 'device-wait-retire:' + uuid.uuid4().hex)
        except StorageError as error:
            if error.code != 'database_conflict':
                raise

    def _wait_key(self, wait_id: str) -> str:
        return _rust_call('desktop_waits_wait_key', {
            'prefix': self.prefix, 'wait_id': sanitize_json(wait_id, nonjson_as_null=False),
        })

    def _pointer_key(self, key: str, conversation_id: str) -> str:
        return _rust_call('desktop_waits_pointer_key', {
            'prefix': self.prefix, 'key': key, 'conversation_id': conversation_id,
        })

    def _pointers(self, prefix: str):
        after = ''
        while True:
            rows = self.client().query('record.list', {
                'namespace': NAMESPACES['pending'], 'prefix': prefix, 'after_key': after,
                'limit': _RECORD_LIST_LIMIT})
            res = _rust_call('desktop_waits_page_validate_rows', {
                'owner': self.owner, 'prefix': prefix, 'max_rows': _RECORD_LIST_LIMIT,
                'take_limit': _RECORD_LIST_LIMIT, 'definition': 'pendingPointer',
                'rows': sanitize_json(rows, nonjson_as_null=False),
            })
            if not res['ok']:
                raise StorageError('database_integrity', res['error'])
            for row in res['checked']:
                yield row
            if len(rows) < _RECORD_LIST_LIMIT:
                return
            after = rows[-1]['key']

    def register(self, *, conversation_id: str, device: dict, reason: str, wake: dict,
                 source: dict) -> tuple[dict, bool]:
        pointer_key = self._pointer_key(device['key'], conversation_id)
        while True:
            pointer = self._get(NAMESPACES['pending'], pointer_key, 'pendingPointer')
            if pointer is None:
                now = _now_ms()
                wait_id = f'dw-{now:013d}-{uuid.uuid4().hex[:12]}'
                ptr_val = _rust_call('desktop_waits_build_records', {
                    'kind': 'pointer', 'owner': self.owner, 'wait_id': wait_id,
                    'conversation_id': conversation_id, 'device_key': device['key'],
                })
                try:
                    pointer_version = self._put(NAMESPACES['pending'], pointer_key, ptr_val, 0)
                except StorageError as error:
                    if error.code != 'database_conflict':
                        raise
                    continue
            else:
                wait_id, pointer_version = pointer['value']['waitId'], pointer['version']
            key = self._wait_key(wait_id)
            row = self._get(NAMESPACES['waits'], key, 'wait')
            if row is None:
                value = _rust_call('desktop_waits_build_records', {
                    'kind': 'wait', 'owner': self.owner, 'wait_id': wait_id,
                    'conversation_id': conversation_id, 'device': device, 'reason': reason,
                    'wake': wake, 'source': source, 'created_at': _now_ms(),
                })
                try:
                    self._put(NAMESPACES['waits'], key, value, 0)
                    return value, True
                except StorageError as error:
                    if error.code != 'database_conflict':
                        raise
                    row = self._get(NAMESPACES['waits'], key, 'wait')
                    if row is None:
                        raise
            if row['value']['state'] == 'pending':
                return deepcopy(row['value']), False
            self._delete_pointer(pointer_key, pointer_version)

    def read(self, wait_id: str) -> dict:
        row = self._get(NAMESPACES['waits'], self._wait_key(wait_id), 'wait')
        if row is None:
            raise DeviceWaitNotFound(wait_id)
        return deepcopy(row['value'])

    def page(self, *, cursor: str | None = None, include_closed: bool = False) -> dict:
        limit = _page_rows()
        prep = _rust_call('desktop_waits_page_prepare', {
            'cursor': sanitize_json(cursor, nonjson_as_null=False),
            'prefix': self.prefix, 'include_closed': include_closed, 'limit': limit,
        })
        rows = self.client().query('record.list', {
            'namespace': NAMESPACES[prep['namespace_key']], 'prefix': prep['prefix'],
            'after_key': prep['after_key'], 'limit': prep['limit']})
        res = _rust_call('desktop_waits_page_validate_rows', {
            'owner': self.owner, 'prefix': self.prefix, 'max_rows': limit + 1,
            'take_limit': limit, 'definition': 'wait' if include_closed else 'pendingPointer',
            'rows': sanitize_json(rows, nonjson_as_null=False),
        })
        if not res['ok']:
            raise StorageError('database_integrity', res['error'])
        values = []
        for row in res['checked']:
            if include_closed:
                values.append(row['value'])
                continue
            named = row['value']
            wait = self._get(NAMESPACES['waits'], self._wait_key(named['waitId']), 'wait')
            if (wait is not None and wait['value']['state'] == 'pending'
                    and wait['value']['conversationId'] == named['conversationId']):
                values.append(wait['value'])
        return _rust_call('desktop_waits_page_finalize', {
            'values': values, 'next_cursor': res['next_cursor'],
        })

    def _close(self, wait_id: str, state: str, *, close_reason=None, delivery=None):
        key = self._wait_key(wait_id)
        while True:
            row = self._get(NAMESPACES['waits'], key, 'wait')
            if row is None:
                raise DeviceWaitNotFound(wait_id)
            tx = _rust_call('desktop_waits_close_transition', {
                'current': row['value'], 'state': state, 'closed_at': _now_ms(),
                'close_reason': close_reason, 'delivery': delivery,
            })
            if not tx['changed']:
                return tx['record'], False
            closed = tx['record']
            try:
                self._put(NAMESPACES['waits'], key, closed, row['version'])
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise
                continue
            break
        pointer_key = self._pointer_key(closed['device']['key'], closed['conversationId'])
        try:
            pointer = self._get(NAMESPACES['pending'], pointer_key, 'pendingPointer')
            if pointer is not None and pointer['value']['waitId'] == wait_id:
                self._delete_pointer(pointer_key, pointer['version'])
        except StorageError:
            logger.warning('[DeviceWait] pointer of closed wait %s kept for the next scan',
                           wait_id, exc_info=True)
        return closed, True

    def cancel(self, wait_id: str, *, reason: str = 'owner_cancelled') -> dict:
        return public_view(self._close(wait_id, 'cancelled', close_reason=reason)[0])

    def cancel_conversation(self, conversation_id: str, *, reason: str) -> list[str]:
        cancelled = []
        for pointer in list(self._pointers(self.prefix)):
            if pointer['value']['conversationId'] != conversation_id:
                continue
            try:
                _, changed = self._close(pointer['value']['waitId'], 'cancelled', close_reason=reason)
            except DeviceWaitNotFound:
                self._delete_pointer(pointer['key'], pointer['version'])
                continue
            if changed:
                cancelled.append(pointer['value']['waitId'])
        return cancelled

    def deliver(self, pointer: Mapping, connection: Mapping, *, dispatch=None) -> dict:
        named = pointer['value']
        row = self._get(NAMESPACES['waits'], self._wait_key(named['waitId']), 'wait')
        if row is None:
            return {'waitId': named['waitId'], 'outcome': 'incomplete'}
        if (row['value']['state'] != 'pending'
                or row['value']['conversationId'] != named['conversationId']):
            self._delete_pointer(pointer['key'], pointer['version'])
            return {'waitId': named['waitId'], 'outcome': 'stale'}
        record = row['value']
        from lib.turn_initiation import INITIATOR_PROACTIVE, stamp_initiator
        message = stamp_initiator({'role': 'user', 'content': render_notice(record, connection)},
                                  INITIATOR_PROACTIVE)
        if dispatch is None:
            from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
        from lib.scheduler._shared import continuation_policy
        command_id = wake_command_id(self.owner, record['waitId'])
        tools_config = deepcopy(record['wake']['toolsConfig'])
        disposition = dispatch(
            record['conversationId'], message, tools_config,
            user_id=self.owner, command_id=command_id,
            log_prefix=f'[DeviceWait:{record["waitId"]}]', inject_mode='steer',
            config_overrides={**continuation_policy(tools_config),
                              **deepcopy(record['wake']['overrides'])}).disposition
        plan = _rust_call('desktop_waits_deliver_plan', {
            'disposition': disposition, 'wait_id': record['waitId'],
            'connection': dict(connection), 'command_id': command_id, 'now_ms': _now_ms(),
        }, sanitize=True)
        if plan['action'] != 'close':
            return plan['result']
        closed, _ = self._close(
            record['waitId'], plan['state'],
            close_reason=plan['close_reason'], delivery=plan['delivery'],
        )
        return {'waitId': record['waitId'], 'outcome': closed['state'], 'disposition': disposition}


def _bridge_owner(user_id) -> int | None:
    return _rust_call('desktop_waits_bridge_owner', {'user_id': str(user_id or '')})


def deliver_device_waits(connection: Mapping, *, client=None, dispatch=None) -> list[dict]:
    agent_id = str(connection.get('agent_id') or '')
    owner = _bridge_owner(connection.get('user_id'))
    if owner is None or not agent_id:
        return []
    results = []
    try:
        waits = DeviceWaits(owner, client=client)
        pointers = [pointer for key in connection_device_keys(agent_id, connection.get('name') or '')
                    for pointer in waits._pointers(f'{waits.prefix}{key}:')]
    except Exception:
        logger.warning('[DeviceWait] pending waits of device %s unavailable; the next connection '
                       'retries them', agent_id[:12], exc_info=True)
        return results
    for pointer in pointers:
        try:
            results.append(waits.deliver(pointer, connection, dispatch=dispatch))
        except Exception:
            logger.warning('[DeviceWait] wait %s stays pending for the next connection of %s',
                           pointer['value']['waitId'], agent_id[:12], exc_info=True)
    return results


def cancel_conversation_waits(owner: int, conversation_id: str) -> list[str]:
    try:
        return DeviceWaits(owner).cancel_conversation(conversation_id, reason='conversation_deleted')
    except Exception:
        logger.warning('[DeviceWait] waits of deleted conversation %s stay pending; their wake '
                       'finds no conversation and closes them', conversation_id, exc_info=True)
        return []


def _tool_error(code: str, message: str, next_action: str) -> str:
    from lib.tools.result_envelope import typed_tool_error
    return typed_tool_error(code, retryable=False, message=message,
                            next_action=next_action).to_model_text()


def _label(agent: Mapping) -> str:
    return f"{agent.get('name') or agent['agent_id']} (agent {agent['agent_id']})"


def resolve_device(owner: int, selector: str) -> tuple[dict, list[dict]]:
    from lib.desktop import bridge
    agents = bridge.list_agents(user_id=str(owner))
    res = _rust_call('desktop_waits_resolve_device', {
        'selector': selector, 'agents': agents,
    }, sanitize=True)
    if res['ambiguous']:
        raise LookupError(res['labels'])
    return res['device'], agents


def _online_connection(owner: int, device: Mapping) -> dict | None:
    from lib.desktop import bridge
    agents = bridge.list_agents(user_id=str(owner))
    matched_id = _rust_call('desktop_waits_match_online_agent', {
        'device': dict(device), 'agents': agents,
    }, sanitize=True)
    return bridge.online_connection(matched_id, str(owner)) if matched_id else None


def offline_hint(task: Mapping, agent_id: str | None = None) -> str:
    from lib.desktop import bridge
    from lib.project_dispatch.admission import is_dispatch_task
    from lib.tasks_pkg.conversation_delivery import conversation_delivery_available
    if not conversation_delivery_available(task) or is_dispatch_task(task):
        return ''
    agents = bridge.list_agents(user_id=str(task.get('_userId') or ''))
    return _rust_call('desktop_waits_offline_hint', {
        'agent_id': agent_id, 'agents': agents,
    }, sanitize=True)


def await_device(task: dict, arguments: Mapping, *, client=None, dispatch=None) -> str:
    from lib.project_dispatch.admission import is_dispatch_task
    from lib.tasks_pkg.conversation_delivery import completion_conversation_id
    from lib.tasks_pkg.manager import task_user_id
    if is_dispatch_task(task):
        return _tool_error(
            'device_wait_outside_grant',
            'This turn runs under a project assignment grant; a device-online wake would start a '
            'later turn outside that grant, so no wait was registered.',
            'Report the device dependency in your result so your Coordinator or the owner can '
            'wait for the device.')
    try:
        parsed = _rust_call('desktop_waits_await_parse_args', {
            'arguments': sanitize_json(dict(arguments), nonjson_as_null=False),
        })
    except ValueError as error:
        return _tool_error('invalid_arguments', str(error),
                           'Pass device (agent ID or name) and reason.')
    selector, reason = parsed['selector'], parsed['reason']
    owner = int(task_user_id(task))
    conversation_id = completion_conversation_id(task)
    try:
        device, agents = resolve_device(owner, selector)
    except LookupError as error:
        return _tool_error('ambiguous_device', f'Several of your devices are named {selector!r}: {error}.',
                           'Pass the agent ID of the device to wait for.')
    connection = _online_connection(owner, device)
    if connection is not None:
        return (f"{_label(connection)} is online now, so no wait was registered. Run the commands "
                'that need it directly.')
    wait, created = DeviceWaits(owner, client=client).register(
        conversation_id=conversation_id, device=device, reason=reason,
        wake=wake_capture(task.get('config')),
        source={'taskId': str(task.get('id') or ''), 'turnId': task.get('_turnId') or None})
    connection = _online_connection(owner, device)
    if connection is not None:
        deliver_device_waits(connection, client=client, dispatch=dispatch)
        current = DeviceWaits(owner, client=client).read(wait['waitId'])
        if current['state'] == 'delivered':
            return (f"{_label(connection)} connected while the wait was being registered; its "
                    'device-online notice was delivered to this conversation. Continue with the '
                    'device work now.')
    return _rust_call('desktop_waits_await_render_result', {
        'wait': wait, 'device': device, 'created': created, 'agents': agents,
    }, sanitize=True)


__all__ = ['AWAIT_DEVICE_TOOL', 'CONTRACT', 'NAMESPACES', 'DeviceWaitNotFound', 'DeviceWaits',
           'await_device', 'cancel_conversation_waits', 'connection_device_keys',
           'deliver_device_waits', 'device_key', 'offline_hint', 'public_view', 'query_parameters',
           'render_notice', 'resolve_device', 'validate', 'wake_capture', 'wake_command_id']
