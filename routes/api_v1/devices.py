"""Device routing policy routes: Home permission ceilings and default devices.

Shapes: contracts/device_routing_v1.schema.json. Every write commits the
owner's policy record, drops this process's cached copy (inside the commit
path), repeats the invalidation on the execution incarnation and its shards
through the owner command control ``device_policy_reconcile`` and publishes
the ``devices.changed`` wake hint. The response's ``execution`` field reports
``applied``, ``refused``, ``unavailable`` (logged; running Turns of an
unreachable executor keep their cached policy until it answers) or
``not_split``.
"""
from __future__ import annotations

from quart import Blueprint, current_app

from lib.api_response import api_bad_request, api_error, api_not_found, api_ok
from lib.log import get_logger
from lib.openapi import api_meta, media_responses
from lib.request_parser import BadRequest, parse_body
from lib.storage.errors import StorageError

from .auth import request_principal, require_auth

logger = get_logger(__name__)

api_v1_devices_bp = Blueprint('api_v1_devices', __name__)


def _schema(name: str) -> dict:
    from lib.desktop.device_policy import CONTRACT
    from lib.openapi import inline_schema_definition
    return inline_schema_definition(CONTRACT, name)


def _json_response(name: str, description: str) -> dict:
    return {'200': {'description': description,
                    'content': {'application/json': {'schema': _schema(name)}}}}


def _problem(description: str) -> dict:
    return {'description': description, 'content': {'application/problem+json': {
        'schema': {'$ref': '#/components/schemas/Problem'}}}}


_UNCERTAIN_WRITE = 'Write outcome may be unknown; reread current policy, do not assume rollback.'
_POLICY_UNAVAILABLE = 'Device policy storage unavailable; retry the read.'


def _failure(error: Exception):
    from lib.storage import http_status_for_storage_error
    if isinstance(error, StorageError):
        return api_error(error, status=http_status_for_storage_error(error))
    return api_bad_request(str(error))


def _follow_in_execution(owner: int) -> str:
    from lib.tasks_pkg.command_control_runtime import execution_device_policy_reconcile
    from lib.tasks_pkg.command_control_transport import CommandControlUnavailable
    try:
        result = execution_device_policy_reconcile(current_app, user_id=owner)
    except CommandControlUnavailable as exc:
        logger.warning('[Devices] execution host did not drop the device policy: %s', exc)
        return 'unavailable'
    if result is None:
        return 'not_split'
    return 'applied' if result.get('applied') else 'refused'


def _owned_node(owner: int, node_id: str) -> dict | None:
    """Resolve routing capabilities without treating stale bridge presence as ownership."""
    from lib.desktop import list_agents
    from lib.desktop.node_registry import NodeRegistry, valid_node_id
    if not valid_node_id(node_id):
        return None
    registry = NodeRegistry(owner)
    target = registry.policy_target(node_id)
    agents = list_agents(user_id=str(owner))
    if target is not None:
        registered, witness = target
        capabilities = next((agent.get('capabilities') for agent in agents
                             if agent['agent_id'] == node_id
                             and agent.get('key_id') == registered['credentialId']), None)
        return {'capabilities': capabilities, 'kind': registered['kind'], 'witness': witness}
    # An in-process packaged-app node has no remote credential or registry row.
    local = next((agent for agent in agents if agent['agent_id'] == node_id
                  and not agent.get('key_id')), None)
    if local is not None:
        return {**local, 'witness': registry.policy_witness(node_id, None)}
    return None


def _owned_browser(owner: int, client_id: str) -> bool:
    from lib.browser.queue import get_connected_clients
    return any(row['client_id'] == client_id
               for row in get_connected_clients(owner_user_id=str(owner)))


@api_v1_devices_bp.route('/api/v1/devices/permissions', methods=['GET'])
@require_auth
@api_meta(
    summary="The Home ceiling, device switch and effective permissions of the caller's devices",
    description=('Shape: PermissionsListing in contracts/device_routing_v1.schema.json. '
                 'Covers bridge devices, confirmed registry nodes (even before their first '
                 'poll), and stored ceilings; a device without a ceiling is read-only.'),
    tags=['capabilities'],
    responses={**_json_response('PermissionsListing', 'Permissions of every known device'),
               '503': _problem(_POLICY_UNAVAILABLE)},
)
def device_permissions():
    """SYNC on purpose: the policy read blocks on storage I/O."""
    from lib.desktop import list_agents
    from lib.desktop.device_policy import permissions_listing
    from lib.desktop.node_registry import NodeRegistry
    owner = request_principal().require_owner(context='device permissions')
    try:
        registered = (node['nodeId'] for node in NodeRegistry(owner).list() if node['state'] == 'active')
        return api_ok(permissions_listing(owner, list_agents(user_id=str(owner)),
                                          registered_node_ids=registered))
    except (StorageError, ValueError) as error:
        return _failure(error)


@api_v1_devices_bp.route('/api/v1/devices/<node_id>/ceiling', methods=['PUT'])
@require_auth
@api_meta(
    summary="Set the Home permission ceiling of one of the caller's devices",
    description=('Body: CeilingRequest; response: DevicePermissions plus execution '
                 '(contracts/device_routing_v1.schema.json). Effective permissions are this '
                 'ceiling AND the device\'s own switch; raising the ceiling never raises the '
                 'device. Requires expected_revision from a fresh permissions snapshot. '
                 'Applies to running Turns on their next device call.'),
    tags=['capabilities'],
    request_body={'required': True, 'content': {'application/json': {
        'schema': _schema('CeilingRequest')}}},
    responses={**media_responses('application/json'),
               **_json_response('CeilingResponse', 'Committed device permissions'),
               '409': _problem('stale_device_policy: reread device permissions'),
               '503': _problem(_UNCERTAIN_WRITE)},
)
def device_ceiling(node_id):
    from lib.desktop.device_policy import StaleDevicePolicy, permissions_view, set_ceiling
    owner = request_principal().require_owner(context='device permissions')
    try:
        body = parse_body(strict=True, exact=('tiers', 'expected_revision'))
        node = _owned_node(owner, node_id)
        if node is None:
            return api_not_found('Device not found')
        record, rev = set_ceiling(owner, node_id, body.get('tiers'),
                                  expected_revision=body.get('expected_revision'),
                                  nodes=(node['witness'],))
        view = permissions_view(owner, node_id, node.get('capabilities'), record=record,
                                rev=rev, known=node.get('capabilities') is not None)
    except StaleDevicePolicy as error:
        return api_error(str(error), status=409, error_code='stale_device_policy')
    except BadRequest as error:
        return api_bad_request(str(error))
    except StorageError as error:
        # Even a failed acknowledgement can hide a committed revocation.
        _follow_in_execution(owner)
        return _failure(error)
    except ValueError as error:
        return _failure(error)
    return api_ok({**view, 'execution': _follow_in_execution(owner)})


@api_v1_devices_bp.route('/api/v1/devices/defaults', methods=['GET'])
@require_auth
@api_meta(
    summary="The caller's default device per kind",
    description=('Shape: DefaultsResponse in contracts/device_routing_v1.schema.json. A call '
                 'that names no device runs on the default of its kind.'),
    tags=['capabilities'],
    responses={**_json_response('DefaultsResponse', 'Default devices'),
               '503': _problem(_POLICY_UNAVAILABLE)},
)
def device_defaults():
    from lib.desktop.device_policy import policy
    owner = request_principal().require_owner(context='device defaults')
    try:
        record, rev = policy(owner, fresh=True)
    except (StorageError, ValueError) as error:
        return _failure(error)
    return api_ok({'defaults': record['defaults'], 'rev': rev})


@api_v1_devices_bp.route('/api/v1/devices/defaults', methods=['PUT'])
@require_auth
@api_meta(
    summary="Mark or clear the caller's default device per kind",
    description=('Body: DefaultsRequest (null clears, omitted kinds are unchanged); '
                 'response: DefaultsWriteResponse. computer and server name one of '
                 'the caller\'s nodes, browser one of the caller\'s connected browser clients.'),
    tags=['capabilities'],
    request_body={'required': True, 'content': {'application/json': {
        'schema': _schema('DefaultsRequest')}}},
    responses={**media_responses('application/json'),
               **_json_response('DefaultsWriteResponse', 'Committed device defaults'),
               '503': _problem(_UNCERTAIN_WRITE)},
)
def update_device_defaults():
    from lib.desktop.device_policy import set_defaults
    owner = request_principal().require_owner(context='device defaults')
    try:
        body = parse_body(strict=True, exact=('computer', 'server', 'browser'))
        witnesses = {}
        for kind, node_id in body.items():
            if node_id is None:
                continue
            if kind == 'browser':
                if not _owned_browser(owner, node_id):
                    return api_not_found(f'Device not found for {kind}')
            else:
                node = _owned_node(owner, node_id)
                if node is None:
                    return api_not_found(f'Device not found for {kind}')
                witnesses.setdefault(node_id, node['witness'])
        record, rev = set_defaults(owner, body, nodes=tuple(witnesses.values()))
    except BadRequest as error:
        return api_bad_request(str(error))
    except StorageError as error:
        _follow_in_execution(owner)
        return _failure(error)
    except ValueError as error:
        return _failure(error)
    return api_ok({'defaults': record['defaults'], 'rev': rev,
                   'execution': _follow_in_execution(owner)})


@api_v1_devices_bp.route('/api/v1/devices/fabric', methods=['GET'])
@require_auth
@api_meta(
    summary="The caller's Resource Fabric 2.0 projection (nodes, manifests, reachability, workspaces, services, graph)",
    description=('Projects existing node registries, live manifests, SSH hosts, model services, '
                 'distributed workspaces, network observations and exports through the Rust '
                 'tofu-fabric authority. Never returns secrets or credentials.'),
    tags=['capabilities'],
    responses={'200': {'description': 'Resource Center 2.0 projection',
                       'content': {'application/json': {'schema': {'type': 'object'}}}},
               '503': _problem('Resource Fabric binary or storage unavailable')},
)
def device_fabric():
    """SYNC on purpose: invokes local Rust authority + storage read."""
    from lib.desktop import fabric
    owner = request_principal().require_owner(context='resource fabric')
    try:
        config, rev = fabric.load_owner_config(owner)
    except (StorageError, ValueError) as error:
        return _failure(error)
    if not fabric.available():
        return api_ok({
            'available': False,
            'rev': rev,
            'config': config,
            'resource_center': None,
            'graph': None,
        })
    try:
        built = fabric.project_owner_inventory(owner, config_override=config)
        graph = fabric.resource_graph(built['inventory'])
    except fabric.FabricError as error:
        return api_error(str(error), status=503, error_code=error.code)
    return api_ok({
        'available': True,
        'rev': rev,
        'config': config,
        'summary': built.get('summary'),
        'resource_center': built.get('resource_center'),
        'graph': graph,
    })


@api_v1_devices_bp.route('/api/v1/devices/fabric/config', methods=['PUT'])
@require_auth
@api_meta(
    summary="Update the caller's Resource Fabric registrations (SSH hosts, distributed workspaces, grants, services, network exports)",
    description=('Validates the full resulting inventory through the Rust tofu-fabric authority '
                 'before committing via storage CAS and publishing devices.changed.'),
    tags=['capabilities'],
    request_body={'required': True, 'content': {'application/json': {'schema': {'type': 'object'}}}},
    responses={**media_responses('application/json'),
               '200': {'description': 'Committed Resource Fabric configuration',
                       'content': {'application/json': {'schema': {'type': 'object'}}}},
               '400': _problem('Invalid fabric configuration or contract refusal'),
               '503': _problem(_UNCERTAIN_WRITE)},
)
def update_device_fabric_config():
    from lib.desktop import fabric
    owner = request_principal().require_owner(context='resource fabric config')
    try:
        body = parse_body(strict=True, exact=(
            'home_roots', 'ssh_hosts', 'service_nodes', 'grants',
            'workspaces', 'services', 'network_exports', 'task_network_grants',
            'ssh_manifests', 'expected_version',
        ))
        expected = body.pop('expected_version', None)
        saved, rev = fabric.save_owner_config(owner, body, expected_version=expected)
        built = fabric.project_owner_inventory(owner, config_override=saved)
        graph = fabric.resource_graph(built['inventory'])
    except BadRequest as error:
        return api_bad_request(str(error))
    except fabric.FabricUnavailable as error:
        return api_error(str(error), status=503, error_code=error.code)
    except fabric.FabricError as error:
        return api_error(str(error), status=400, error_code=error.code)
    except (StorageError, ValueError) as error:
        return _failure(error)
    return api_ok({
        'rev': rev,
        'config': saved,
        'resource_center': built.get('resource_center'),
        'graph': graph,
    })


@api_v1_devices_bp.route('/api/v1/devices/fabric/ssh-hosts/<node_id>/discover', methods=['POST'])
@require_auth
@api_meta(
    summary="Run basic read-only discovery on an owner-registered SSH host without installing ToFu",
    description=('Executes the Rust tofu-fabric SSH discovery probe against the registered host, '
                 'persists the resulting NodeManifest snapshot and returns it.'),
    tags=['capabilities'],
    responses={'200': {'description': 'Discovered SSH host manifest',
                       'content': {'application/json': {'schema': {'type': 'object'}}}},
               '404': _problem('SSH host not found'),
               '503': _problem('SSH host unreachable or tofu-fabric unavailable')},
)
def discover_ssh_host(node_id):
    from lib.desktop import fabric
    owner = request_principal().require_owner(context='ssh host discovery')
    try:
        config, rev = fabric.load_owner_config(owner)
    except (StorageError, ValueError) as error:
        return _failure(error)
    host = next(
        (h for h in config.get('ssh_hosts') or [] if isinstance(h, dict) and h.get('node_id') == node_id),
        None,
    )
    if host is None:
        return api_not_found(f'SSH host {node_id!r} not found')
    roots = host.get('roots') or []
    root_path = str(roots[0].get('path')) if roots and isinstance(roots[0], dict) and roots[0].get('path') else '/'
    try:
        reply = fabric.ssh_exec(
            host['ssh'],
            root=root_path,
            node_id=node_id,
            resource_id=f'{node_id}.discover',
            filesystem_id=f'{node_id}:root',
            action='discover',
            name=str(host.get('name') or node_id),
        )
        manifest = reply['manifest']
        existing = [
            m for m in config.get('ssh_manifests') or []
            if not (isinstance(m, dict) and (m.get('node') or {}).get('id') == node_id)
        ]
        existing.append(manifest)
        config['ssh_manifests'] = existing
        _, new_rev = fabric.save_owner_config(owner, config, expected_version=rev)
    except fabric.FabricError as error:
        return api_error(str(error), status=503, error_code=error.code)
    except (StorageError, ValueError) as error:
        return _failure(error)
    return api_ok({'rev': new_rev, 'manifest': manifest})
