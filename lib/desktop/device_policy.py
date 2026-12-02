"""Home permission ceilings and owner-marked default devices (contracts/device_routing_v1.schema.json)."""
from __future__ import annotations

from copy import deepcopy
import json
from pathlib import Path
import threading
import uuid

from lib.agent_core.storage_errors import StorageError
from lib.identity import require_user_id
from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call, sanitize_json

logger = get_logger(__name__)

CONTRACT = json.loads((Path(__file__).resolve().parents[2] / 'contracts' /
                       'device_routing_v1.schema.json').read_text(encoding='utf-8'))
NAMESPACE = CONTRACT['x-namespace']
KINDS = tuple(CONTRACT['x-kinds'])
LIVENESS_WINDOW_S = CONTRACT['x-liveness-window-seconds']
CEILING_TIERS = tuple(CONTRACT['$defs']['Ceiling']['required'])


class PolicyNotFound(LookupError):
    """The node or device is not the owner's."""


class StaleDevicePolicy(ValueError):
    """The caller's ceiling snapshot is no longer current."""


def validate(value, name: str):
    _rust_call('desktop_policy_validate', {
        'name': name, 'value': sanitize_json(value, nonjson_as_null=False),
    })
    return value


def _empty(owner: int) -> dict:
    return _rust_call('desktop_policy_empty', {'owner': owner})


def _default_client(write=False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


_cache: dict[int, tuple[dict, int]] = {}
_cache_lock = threading.Lock()
_generation = [0]


def invalidate(owner=None) -> None:
    with _cache_lock:
        _generation[0] += 1
        if owner is None:
            _cache.clear()
        else:
            _cache.pop(require_user_id(owner, context='device policy'), None)


def _read(owner: int, client) -> tuple[dict, int]:
    row = client().query('record.get', {'namespace': NAMESPACE, 'key': str(owner)})
    if row is None:
        return _empty(owner), 0
    try:
        checked = _rust_call('desktop_policy_checked_row', {
            'owner': owner, 'row': sanitize_json(row, nonjson_as_null=False),
        })
    except (KeyError, TypeError, ValueError) as error:
        raise StorageError('database_integrity', 'Invalid device policy record') from error
    return checked['value'], checked['version']


def policy(owner, *, client=None, fresh=False) -> tuple[dict, int]:
    owner = require_user_id(owner, context='device policy')
    if fresh or client is not None:
        return _read(owner, client or _default_client)
    with _cache_lock:
        cached = _cache.get(owner)
        generation = _generation[0]
    if cached is not None:
        return deepcopy(cached[0]), cached[1]
    value, rev = _read(owner, _default_client)
    with _cache_lock:
        if _generation[0] == generation:
            _cache[owner] = (value, rev)
    return deepcopy(value), rev


def _mutate(
    owner,
    change=None,
    *,
    client=None,
    ceiling_write=None,
    nodes=(),
    keep_policy=False,
    op_kind=None,
    op_args=None,
) -> tuple[dict, int]:
    owner = require_user_id(owner, context='device policy')
    reader = client or _default_client
    cw_payload = (
        {'expected': ceiling_write[0], 'node_id': ceiling_write[1], 'ceiling': ceiling_write[2]}
        if ceiling_write is not None else None
    )
    has_nodes = bool(nodes)
    has_next = any('next' in node for node in nodes)
    while True:
        value, version = _read(owner, reader)
        updated_custom = change(deepcopy(value)) if op_kind is None and change is not None else None
        plan = _rust_call('desktop_policy_mutate_plan', {
            'value': value,
            'version': version,
            'ceiling_write': cw_payload,
            'has_nodes': has_nodes,
            'keep_policy': keep_policy,
            'has_next_in_nodes': has_next,
            'op_kind': op_kind or 'custom',
            'op_args': op_args,
            'updated': updated_custom,
        })
        action = plan['action']
        if action == 'stale':
            raise StaleDevicePolicy(plan['message'])
        if action == 'recover_no_nodes':
            invalidate(owner)
            _notify_changed(owner, version)
            return plan['value'], plan['version']
        if action == 'recover_check_only':
            return _commit_policy(owner, reader, plan['value'], plan['version'], nodes, check_only=True)
        if action == 'return_unchanged':
            return plan['value'], plan['version']
        if action == 'commit_check_only':
            try:
                return _commit_policy(owner, reader, plan['value'], plan['version'], nodes, check_only=True)
            except StorageError as error:
                if error.code == 'database_conflict' and _read(owner, reader)[1] != version:
                    continue
                raise
        try:
            return _commit_policy(owner, reader, plan['value'], version, nodes)
        except StorageError as error:
            if error.code == 'database_conflict' and (not has_nodes or _read(owner, reader)[1] != version):
                continue
            raise


def _commit_policy(owner, reader, updated, version, nodes, *, check_only=False):
    payload = {'namespace': NAMESPACE, 'key': str(owner), 'value': updated,
               'expected_version': version}
    if nodes:
        payload.update(owner=owner, nodes=list(nodes), check_only=check_only)
    operation = 'record.device_policy_commit' if nodes else 'record.put'
    try:
        receipt = reader(write=True).command(operation, payload, 'device-policy:' + uuid.uuid4().hex)
    except StorageError:
        invalidate(owner)
        raise
    rev = receipt['version'] if nodes else int((receipt or {}).get('version') or version + 1)
    invalidate(owner)
    _notify_changed(owner, rev)
    return updated, rev


def _notify_changed(owner: int, rev=None) -> None:
    try:
        from lib.agent_core.events import build_push_frame
        from lib.agent_core.push import push_event
        fields = {'userId': owner}
        if rev is not None:
            fields['rev'] = int(rev)
        push_event('notify', '__devices__', build_push_frame('devices.changed', **fields),
                   user_id=owner)
    except Exception as error:
        logger.debug('[DevicePolicy] devices.changed push skipped: %s', error)


def notify_devices_changed(owner) -> None:
    try:
        owner = require_user_id(owner, context='device policy')
    except ValueError:
        return
    _notify_changed(owner)


def ceiling_tiers(record: dict, node_id: str) -> dict:
    return _rust_call('desktop_policy_ceiling_tiers', {'record': record, 'node_id': node_id}, sanitize=True)


def device_tiers(capabilities) -> dict:
    from lib.desktop_wire.node_protocol import granted_tiers
    return granted_tiers(capabilities)


def intersect(home: dict, device: dict) -> dict:
    return _rust_call('desktop_policy_intersect', {'home': home, 'device': device}, sanitize=True)


def home_tiers(owner, node_id: str) -> dict:
    try:
        record, _rev = policy(owner)
    except (StorageError, ValueError) as error:
        logger.warning('[DevicePolicy] ceiling unavailable for node %s; read-only: %s',
                       str(node_id)[:8], error)
        record = {'ceilings': {}}
    return ceiling_tiers(record, node_id)


def effective_tiers(owner, node_id: str, capabilities) -> dict:
    return intersect(home_tiers(owner, node_id), device_tiers(capabilities))


def permissions_view(owner, node_id: str, capabilities=None, *, record=None, rev=None,
                     known=None) -> dict:
    if record is None:
        record, rev = policy(owner)
    home = ceiling_tiers(record, node_id)
    device = None if (known is False or (known is None and capabilities is None)) \
        else device_tiers(capabilities)
    return _rust_call('desktop_policy_permissions_view', {
        'node_id': node_id, 'home': home, 'device': device, 'rev': int(rev or 0),
    })


def permissions_listing(owner, agents, *, registered_node_ids=()) -> dict:
    record, rev = policy(owner, fresh=True)
    by_id = {agent['agent_id']: device_tiers(agent.get('capabilities')) for agent in agents}
    all_ids = dict.fromkeys((*by_id, *registered_node_ids, *record['ceilings']))
    entries = [
        {'node_id': nid, 'home': ceiling_tiers(record, nid), 'device': by_id.get(nid)}
        for nid in all_ids
    ]
    return _rust_call('desktop_policy_permissions_listing', {'entries': entries, 'rev': rev})


def set_ceiling(owner, node_id: str, tiers: dict, *, expected_revision: int,
                client=None, nodes=()) -> tuple[dict, int]:
    prep = _rust_call('desktop_policy_prepare_ceiling', {
        'node_id': sanitize_json(node_id, nonjson_as_null=False),
        'tiers': sanitize_json(tiers, nonjson_as_null=False),
        'expected_revision': sanitize_json(expected_revision, nonjson_as_null=False),
    })
    return _mutate(
        owner, client=client,
        ceiling_write=(expected_revision, prep['node_id'], prep['ceiling']),
        nodes=nodes, op_kind='set_ceiling', op_args=prep,
    )


def defaults(owner) -> dict:
    record, _rev = policy(owner)
    return dict(record['defaults'])


def set_defaults(owner, changes: dict, *, client=None, nodes=()) -> tuple[dict, int]:
    validate(changes, 'DefaultsRequest')
    return _mutate(owner, client=client, nodes=nodes, op_kind='set_defaults',
                   op_args={'changes': changes})


def commit_node_metadata(owner, witness, *, client=None):
    return _mutate(owner, client=client, nodes=(witness,), keep_policy=True, op_kind='noop')


def forget_node(owner, node_id: str, *, client=None, nodes=()) -> tuple[dict, int]:
    return _mutate(owner, client=client, nodes=nodes, op_kind='forget_node',
                   op_args={'node_id': node_id})


def transfer_node(owner, old_node_id: str, new_node_id: str, *, client=None, nodes=()) -> tuple[dict, int]:
    return _mutate(owner, client=client, nodes=nodes, op_kind='transfer_node',
                   op_args={'old_node_id': old_node_id, 'new_node_id': new_node_id})


__all__ = [
    'CEILING_TIERS', 'CONTRACT', 'KINDS', 'LIVENESS_WINDOW_S', 'NAMESPACE', 'PolicyNotFound',
    'ceiling_tiers', 'defaults', 'device_tiers', 'effective_tiers', 'forget_node',
    'home_tiers', 'intersect', 'invalidate', 'notify_devices_changed', 'permissions_listing',
    'permissions_view', 'policy', 'set_ceiling', 'set_defaults', 'transfer_node', 'validate',
]
