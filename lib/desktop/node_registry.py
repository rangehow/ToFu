"""Home node registry: durable node records, confirmation, revocation, admission."""
from __future__ import annotations

import asyncio
from collections.abc import Mapping
from dataclasses import dataclass
import json
from pathlib import Path
import threading
import time
import uuid

from lib.agent_core.storage_errors import StorageError
from lib.desktop_wire.node_protocol import fingerprint
from lib.identity import require_user_id
from lib.log import audit_log, get_logger
from serverctl_pkg._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)

CONTRACT = json.loads((Path(__file__).resolve().parents[2] / 'contracts' /
                       'desktop_node_registry_v1.schema.json').read_text(encoding='utf-8'))
NAMESPACES = CONTRACT['namespaces']
CREDENTIAL_ORIGIN = CONTRACT['x-credential-origin']
DEVICES_PUSH_TASK_ID = '__devices__'
_RECORD_LIST_LIMIT = 1000


class NodeNotFound(LookupError):
    """No node with this ID belongs to the owner."""


class NodeStateError(ValueError):
    """The requested transition does not apply to the node's current state."""


def validate(value, name: str):
    _rust_call('desktop_node_validate', {
        'name': name, 'value': sanitize_json(value, nonjson_as_null=False),
    })
    return value


def valid_node_id(value) -> bool:
    return _rust_call('desktop_node_valid_id', {
        'value': sanitize_json(value, nonjson_as_null=False),
    })


@dataclass
class _Presence:
    boot_id: str = ''
    superseded: dict | None = None
    route: str | None = None
    rtt_ms: int | None = None
    running: int = 0
    seen: float = 0.0


_PRESENCE: dict[tuple[int, str], _Presence] = {}
_WAITERS: dict[tuple[int, str], set] = {}
_LOCK = threading.Lock()


def _liveness_window() -> float:
    from lib.desktop.bridge import _CONNECTED_WINDOW_S
    return float(_CONNECTED_WINDOW_S)


def _observe_boot(owner: int, node_id: str, boot_id: str, frame: Mapping) -> str:
    now = time.monotonic()
    window = _liveness_window()
    with _LOCK:
        presence = _PRESENCE.setdefault((owner, node_id), _Presence(superseded={}))
        res = _rust_call('desktop_node_observe_boot', {
            'presence': {
                'boot_id': presence.boot_id,
                'superseded': dict(presence.superseded or {}),
                'route': presence.route,
                'rtt_ms': presence.rtt_ms,
                'running': presence.running,
                'seen': presence.seen,
            },
            'boot_id': boot_id,
            'frame': sanitize_json(dict(frame), nonjson_as_null=False),
            'now': now,
            'window': window,
        })
        p = res['presence']
        presence.boot_id = p['boot_id']
        presence.superseded = p['superseded']
        presence.route = p['route']
        presence.rtt_ms = p['rtt_ms']
        presence.running = p['running']
        presence.seen = p['seen']
        return res['outcome']


def transport_facts(owner: int, node_id: str) -> dict:
    with _LOCK:
        presence = _PRESENCE.get((int(owner), node_id))
        if presence is None:
            return {'route': None, 'rtt_ms': None, 'running': 0}
        return {'route': presence.route, 'rtt_ms': presence.rtt_ms, 'running': presence.running}


def _online(owner: int, node_id: str) -> bool:
    from lib.desktop.bridge import online_connection
    return online_connection(node_id, str(owner)) is not None


def _forget_presence(owner: int, node_id: str) -> None:
    with _LOCK:
        _PRESENCE.pop((owner, node_id), None)


async def wait_for_confirmation(owner: int, node_id: str, timeout: float) -> None:
    loop = asyncio.get_running_loop()
    event = asyncio.Event()
    entry = (loop, event)
    key = (int(owner), node_id)
    with _LOCK:
        _WAITERS.setdefault(key, set()).add(entry)
    try:
        await asyncio.wait_for(event.wait(), timeout=max(0.0, timeout))
    except asyncio.TimeoutError:
        pass
    finally:
        with _LOCK:
            waiters = _WAITERS.get(key)
            if waiters is not None:
                waiters.discard(entry)
                if not waiters:
                    del _WAITERS[key]


def _wake(owner: int, node_id: str) -> None:
    with _LOCK:
        waiters = list(_WAITERS.get((owner, node_id)) or ())
    for loop, event in waiters:
        try:
            loop.call_soon_threadsafe(event.set)
        except RuntimeError:
            continue


def notify_devices_changed(owner: int) -> None:
    try:
        from lib.agent_core.events import build_push_frame
        from lib.agent_core.push import push_event
        push_event('notify', DEVICES_PUSH_TASK_ID,
                   build_push_frame('devices.changed', userId=owner, rev=time.time_ns() // 1_000_000),
                   user_id=owner)
    except Exception as exc:
        logger.debug('[NodeRegistry] devices.changed push skipped: %s', exc)


@dataclass(frozen=True)
class Admission:
    state: str
    node_id: str
    fingerprint: str | None = None
    reason: str = ''
    restarted: bool = False
    kind: str | None = None

    @property
    def admitted(self) -> bool:
        return self.state == 'active'


class NodeRegistry:
    """One owner's node records, credential index and transitions."""

    def __init__(self, owner: int, *, tenant_id: str | None = None, client=None):
        self.owner = require_user_id(owner, context='node registry')
        self.tenant_id = tenant_id
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.prefix = f'{self.owner}:'

    def _checked(self, row, definition):
        try:
            _rust_call('desktop_node_checked_row', {
                'owner': self.owner, 'definition': definition,
                'row': sanitize_json(row, nonjson_as_null=False),
            })
        except (KeyError, TypeError, ValueError) as error:
            raise StorageError('database_integrity', 'Invalid node registry record') from error
        return row

    def _get(self, namespace: str, key: str, definition: str):
        row = self.client().query('record.get', {'namespace': namespace, 'key': key})
        return None if row is None else self._checked(row, definition)

    def _put(self, namespace: str, key: str, value: dict, version: int) -> int:
        receipt = self.client(write=True).command('record.put', {
            'namespace': namespace, 'key': key, 'value': value, 'expected_version': version,
        }, 'desktop-node:' + uuid.uuid4().hex)
        return int((receipt or {}).get('version') or version + 1)

    def _delete(self, namespace: str, key: str, version: int) -> None:
        try:
            self.client(write=True).command('record.delete', {
                'namespace': namespace, 'key': key, 'expected_version': version,
            }, 'desktop-node-delete:' + uuid.uuid4().hex)
        except StorageError as error:
            if error.code != 'database_conflict':
                raise

    def _node_key(self, node_id: str) -> str:
        if not valid_node_id(node_id):
            raise NodeNotFound(node_id)
        return self.prefix + node_id

    def _node_row(self, node_id: str):
        return self._get(NAMESPACES['nodes'], self._node_key(node_id), 'nodeRecord')

    @staticmethod
    def policy_witness(node_id, row, *, active=False):
        return _rust_call('desktop_node_policy_witness', {
            'node_id': node_id, 'row': row, 'active': active,
        }, sanitize=True)

    def policy_target(self, node_id):
        row = self._node_row(node_id) if valid_node_id(node_id) else None
        if row is None or row['value']['state'] != 'active':
            return None
        return row['value'], self.policy_witness(node_id, row, active=True)

    def _bind_credential(self, credential_id: str, node_id: str) -> None:
        key = self.prefix + credential_id
        value = validate({'version': 1, 'owner': self.owner, 'credentialId': credential_id,
                          'nodeId': node_id}, 'credentialIndex')
        while True:
            row = self._get(NAMESPACES['credentials'], key, 'credentialIndex')
            if row is not None and row['value'] == value:
                return
            try:
                self._put(NAMESPACES['credentials'], key, value, row['version'] if row else 0)
                return
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise

    def _unbind_credential(self, credential_id: str) -> None:
        row = self._get(NAMESPACES['credentials'], self.prefix + credential_id, 'credentialIndex')
        if row is not None:
            self._delete(NAMESPACES['credentials'], self.prefix + credential_id, row['version'])

    def _mutate(self, node_id: str, change, *, reset_policy=False):
        while True:
            row = self._node_row(node_id)
            if row is None:
                raise NodeNotFound(node_id)
            updated = change(dict(row['value']))
            if updated is None:
                return row['value']
            validate(updated, 'nodeRecord')
            try:
                from lib.desktop import device_policy
                witness = dict(self.policy_witness(node_id, row, active=row['value']['state'] == 'active'),
                               next=updated)
                if reset_policy and (row['value']['state'] != updated['state']
                                     or row['value']['credentialId'] != updated['credentialId']):
                    device_policy.forget_node(self.owner, node_id, nodes=(witness,), client=self.client)
                else:
                    device_policy.commit_node_metadata(self.owner, witness, client=self.client)
                return updated
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise
                if reset_policy:
                    raise NodeStateError('Device changed during confirmation. Refresh before retrying.') from error

    def get(self, node_id: str) -> dict | None:
        row = self._node_row(node_id) if valid_node_id(node_id) else None
        return None if row is None else row['value']

    def list(self) -> list[dict]:
        out, after = [], ''
        while True:
            rows = self.client().query('record.list', {
                'namespace': NAMESPACES['nodes'], 'prefix': self.prefix, 'after_key': after,
                'limit': _RECORD_LIST_LIMIT})
            if not isinstance(rows, list):
                raise StorageError('database_integrity', 'Invalid node registry page')
            for row in rows:
                if not isinstance(row, Mapping) or not str(row.get('key') or '').startswith(self.prefix):
                    raise StorageError('database_integrity', 'Node registry page escaped its owner')
                out.append(self._checked(row, 'nodeRecord')['value'])
            if len(rows) < _RECORD_LIST_LIMIT:
                return out
            after = rows[-1]['key']

    def record_pairing(self, *, node_id: str, credential_id: str, name: str, platform: str,
                       kind: str, previous_node_id: str = '') -> dict:
        now = time.time()
        self._bind_credential(credential_id, node_id)
        key = self._node_key(node_id)
        superseded = []
        while True:
            row = self._node_row(node_id)
            predecessor = (self.get(previous_node_id)
                           if (row is None or row['value']['state'] != 'active') and previous_node_id != node_id
                           else None)
            plan = _rust_call('desktop_node_plan_pairing', {
                'owner': self.owner, 'node_id': node_id, 'credential_id': credential_id,
                'name': name, 'platform': platform, 'kind': kind,
                'previous_node_id': previous_node_id, 'now': now,
                'row': row, 'predecessor': predecessor,
            })
            superseded.extend(plan['superseded'])
            value = plan['value']
            try:
                if row is None:
                    self._put(NAMESPACES['nodes'], key, value, 0)
                else:
                    from lib.desktop import device_policy
                    device_policy.commit_node_metadata(self.owner, plan['witness'], client=self.client)
                break
            except StorageError as error:
                if error.code != 'database_conflict':
                    raise
        self._revoke(superseded, node_id)
        audit_log('desktop_node_paired', owner_user_id=self.owner, node_id=node_id,
                  credential=credential_id, replacement=value['state'] == 'active')
        notify_devices_changed(self.owner)
        return value

    def confirm(self, node_id: str, *, name: str | None = None) -> dict:
        revoked, predecessors = [], []

        def change(value):
            plan = _rust_call('desktop_node_plan_confirm', {
                'value': value, 'name': name, 'now': time.time(),
            })
            revoked.extend(plan['revoked'])
            predecessors.extend(tuple(p) for p in plan['predecessors'])
            return plan['value']

        value = self._mutate(node_id, change, reset_policy=True)
        disconnected = self._revoke(revoked, node_id)
        for credential in revoked:
            self._unbind_credential(credential)
        for predecessor, credential in predecessors:
            if credential is None or _online(self.owner, predecessor):
                continue
            try:
                disconnected += self.forget(
                    predecessor, reason='replaced', expected_credential=credential,
                    transfer_to=(node_id, value['credentialId']))['disconnected']
            except NodeNotFound:
                pass
        audit_log('desktop_node_confirmed', owner_user_id=self.owner, node_id=node_id,
                  replaced=revoked, predecessors=[node for node, _ in predecessors])
        _wake(self.owner, node_id)
        notify_devices_changed(self.owner)
        return {'node_id': node_id, 'state': value['state'], 'revoked_credentials': revoked,
                'disconnected': disconnected}

    def reject(self, node_id: str) -> dict:
        row = self._node_row(node_id)
        if row is None:
            raise NodeNotFound(node_id)
        if row['value']['state'] == 'pending':
            return self.forget(node_id, reason='rejected')
        revoked = []

        def change(value):
            plan = _rust_call('desktop_node_plan_reject', {'value': value})
            revoked.extend(plan['revoked'])
            return plan['value']

        value = self._mutate(node_id, change)
        self._revoke(revoked, node_id)
        for credential in revoked:
            self._unbind_credential(credential)
        audit_log('desktop_node_replacement_rejected', owner_user_id=self.owner, node_id=node_id)
        _wake(self.owner, node_id)
        notify_devices_changed(self.owner)
        return {'node_id': node_id, 'state': value['state'], 'revoked_credentials': revoked,
                'disconnected': []}

    def rename(self, node_id: str, name: str) -> dict:
        def change(value):
            plan = _rust_call('desktop_node_plan_rename', {'value': value, 'name': name})
            return plan['value'] if plan['changed'] else None
        value = self._mutate(node_id, change)
        notify_devices_changed(self.owner)
        return {'node_id': node_id, 'state': value['state']}

    def forget(self, node_id: str, *, reason: str = 'removed',
               expected_credential=None, transfer_to=None) -> dict:
        row = self._node_row(node_id)
        target = self.policy_target(transfer_to[0]) if (row is not None and transfer_to) else None
        plan = _rust_call('desktop_node_plan_forget', {
            'node_id': node_id, 'row': row, 'expected_credential': expected_credential,
            'transfer_to': list(transfer_to) if transfer_to else None,
            'target_record': target[0] if target else None,
        })
        credentials = plan['credentials']
        from lib.desktop import device_policy
        disconnected = self._revoke(credentials, node_id)
        try:
            if target is None:
                device_policy.forget_node(self.owner, node_id, nodes=(plan['witness'],), client=self.client)
            else:
                device_policy.transfer_node(self.owner, node_id, transfer_to[0],
                                            nodes=(plan['witness'], target[1]), client=self.client)
        except StorageError as error:
            if error.code != 'database_conflict':
                raise
            raise NodeStateError('Device changed during removal. Refresh before trying again.') from error
        for credential in credentials:
            self._unbind_credential(credential)
        _forget_presence(self.owner, node_id)
        audit_log('desktop_node_forgotten', owner_user_id=self.owner, node_id=node_id,
                  reason=reason, credentials=credentials)
        _wake(self.owner, node_id)
        notify_devices_changed(self.owner)
        return {'node_id': node_id, 'state': 'removed', 'revoked_credentials': credentials,
                'disconnected': disconnected}

    def forget_credential(self, credential_id: str) -> dict | None:
        row = self._get(NAMESPACES['credentials'], self.prefix + credential_id, 'credentialIndex')
        if row is None:
            return None
        node_id = row['value']['nodeId']
        record = self.get(node_id)
        action = _rust_call('desktop_node_plan_forget_credential', {
            'credential_id': credential_id, 'record': record,
        })['action']
        if action == 'forget':
            try:
                return self.forget(node_id, reason='credential_revoked', expected_credential=credential_id)
            except NodeNotFound:
                return None
        if action == 'reject':
            return self.reject(node_id)
        self._unbind_credential(credential_id)
        return None

    def _revoke(self, credentials, node_id: str) -> list:
        from lib.api_keys import revoke_key
        from lib.desktop import disconnect_credential
        disconnected = []
        for credential in credentials:
            try:
                revoke_key(credential, owner_user_id=self.owner, tenant_id=self.tenant_id)
            except LookupError:
                pass
            disconnected.extend(disconnect_credential(credential, str(self.owner)))
        return disconnected

    def admit_poll(self, *, credential_id: str, agent_id: str, frame: Mapping) -> Admission:
        if not valid_node_id(agent_id):
            return Admission('conflict', str(agent_id)[:128], reason='invalid_node_id')
        row = self._node_row(agent_id)
        value = row['value'] if row else None
        bound = None
        if not (value and (value['credentialId'] == credential_id
                           or (value.get('replacement') or {}).get('credentialId') == credential_id)):
            index = self._get(NAMESPACES['credentials'], self.prefix + credential_id, 'credentialIndex')
            if index is not None:
                bound = self.get(index['value']['nodeId'])
        plan = _rust_call('desktop_node_plan_admit_poll', {
            'credential_id': credential_id, 'agent_id': agent_id,
            'node_value': value, 'bound_value': bound,
        })
        action = plan['action']
        if action == 'return':
            return Admission(**plan['admission'])
        if action == 'observe_boot':
            boot_id = frame.get('boot_id')
            boot = _observe_boot(self.owner, agent_id, boot_id if isinstance(boot_id, str) else '', frame)
            if boot == 'superseded':
                self._record_conflict(agent_id, 'duplicate_boot', agent_id)
                return Admission('conflict', agent_id, plan['fingerprint'], 'duplicate_boot')
            return Admission('active', agent_id, plan['fingerprint'], restarted=boot == 'restarted',
                             kind=plan['kind'])
        if action == 'conflict':
            self._record_conflict(plan['conflict_node_id'], plan['reason'], plan['conflict_agent_id'])
            return Admission(**plan['admission'])
        return self._adopt(credential_id, agent_id, frame)

    def _adopt(self, credential_id: str, agent_id: str, frame: Mapping) -> Admission:
        from lib.api_keys import get_key_by_id
        key = get_key_by_id(credential_id, owner_user_id=self.owner, tenant_id=self.tenant_id)
        plan = _rust_call('desktop_node_plan_adopt', {
            'owner': self.owner, 'credential_id': credential_id, 'agent_id': agent_id,
            'credential_origin': CREDENTIAL_ORIGIN, 'now': time.time(),
            'frame': sanitize_json(dict(frame), nonjson_as_null=False),
            'key': sanitize_json(key, nonjson_as_null=False),
        })
        if plan['action'] == 'return':
            return Admission(**plan['admission'])
        self._bind_credential(credential_id, agent_id)
        try:
            from lib.desktop import device_policy
            device_policy.forget_node(self.owner, agent_id, nodes=(plan['witness'],), client=self.client)
        except StorageError as error:
            if error.code != 'database_conflict':
                raise
            return self.admit_poll(credential_id=credential_id, agent_id=agent_id, frame=frame)
        audit_log('desktop_node_adopted', owner_user_id=self.owner, node_id=agent_id,
                  credential=credential_id)
        notify_devices_changed(self.owner)
        return self.admit_poll(credential_id=credential_id, agent_id=agent_id, frame=frame)

    def _record_conflict(self, node_id: str, reason: str, agent_id: str) -> None:
        changed = []

        def change(value):
            plan = _rust_call('desktop_node_plan_record_conflict', {
                'value': value, 'reason': reason, 'agent_id': agent_id, 'now': time.time(),
            })
            if not plan['changed']:
                return None
            changed.append(True)
            return plan['value']

        try:
            self._mutate(node_id, change)
        except NodeNotFound:
            return
        if changed:
            audit_log('desktop_node_identity_conflict', owner_user_id=self.owner, node_id=node_id,
                      reason=reason, agent_id=agent_id[:128])
            notify_devices_changed(self.owner)


__all__ = ['Admission', 'CONTRACT', 'CREDENTIAL_ORIGIN', 'DEVICES_PUSH_TASK_ID', 'NAMESPACES',
           'NodeNotFound', 'NodeRegistry', 'NodeStateError', 'fingerprint', 'notify_devices_changed',
           'transport_facts', 'valid_node_id', 'wait_for_confirmation']
