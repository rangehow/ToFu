"""Thin JSON boundary to the Rust resource-fabric authority.

The decisions live in ``packages/tofu-resource-fabric`` (``tofu-fabric``):
inventory normalization, ``tofu://`` workspace resolution, placement,
capability checks, service topology, version checks and retry decisions. This
module only locates that binary, sends one JSON object on stdin and decodes one
JSON object from stdout. It intentionally owns no inventory, no cache, no
retry loop and no fallback implementation.

Entry points: :func:`available`, :func:`build_inventory`,
:func:`resource_center`, :func:`resolve_path`, :func:`resolve_uri`,
:func:`place`, :func:`capabilities`, :func:`version_check`,
:func:`retry_decision`. Dependencies: the Python standard library only.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

#: A local decision call is cheap; this bound only prevents a wedged binary
#: from hanging a tool turn. It is a liveness contract, not a tuning setting.
DEFAULT_TIMEOUT_S = 30.0

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CANDIDATE_DIRS = (
    _REPO_ROOT / 'target' / 'release',
    _REPO_ROOT / 'target' / 'debug',
    _REPO_ROOT / 'packages' / 'tofu-resource-fabric' / 'target' / 'release',
    _REPO_ROOT / 'packages' / 'tofu-resource-fabric' / 'target' / 'debug',
)


class FabricError(RuntimeError):
    """A typed refusal or transport failure from the fabric boundary."""

    def __init__(self, code: str, message: str, reasons: list[str] | None = None):
        super().__init__(message)
        self.code = str(code)
        self.message = str(message)
        self.reasons = list(reasons or [])

    def __str__(self) -> str:
        if self.reasons:
            return f'{self.code}: {self.message} ({"; ".join(self.reasons)})'
        return f'{self.code}: {self.message}'


class FabricUnavailable(FabricError):
    """The Rust authority is not built or cannot be executed on this host."""


def binary_path() -> Path | None:
    """Locate the built ``tofu-fabric`` binary without inventing a fallback."""
    for directory in _CANDIDATE_DIRS:
        candidate = directory / 'tofu-fabric'
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    found = shutil.which('tofu-fabric')
    return Path(found) if found else None


def available() -> bool:
    return binary_path() is not None


def call(
    command: str,
    payload: dict[str, Any],
    *,
    timeout: float = DEFAULT_TIMEOUT_S,
) -> dict[str, Any]:
    """Run one fabric command and return its decoded ``ok`` object.

    Raises :class:`FabricUnavailable` when the binary is absent,
    :class:`FabricError` for a typed refusal or an unreadable reply. No shell is
    involved; model/user data travels as JSON on stdin, never as argv.
    """
    path = binary_path()
    if path is None:
        raise FabricUnavailable(
            'fabric_unavailable',
            'the tofu-fabric binary is not built; run `cargo build -p '
            'tofu-resource-fabric` in the repository',
        )
    try:
        body = json.dumps(payload, ensure_ascii=False, allow_nan=False).encode('utf-8')
    except (TypeError, ValueError) as error:
        raise FabricError('invalid_request', f'fabric payload is not JSON: {error}') from error
    try:
        completed = subprocess.run(
            [str(path), command],
            input=body,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as error:
        raise FabricError(
            'fabric_timeout', f'fabric command {command!r} exceeded {timeout:g}s'
        ) from error
    except OSError as error:
        raise FabricUnavailable(
            'fabric_unavailable', f'cannot execute {path}: {error}'
        ) from error
    text = completed.stdout.decode('utf-8', 'replace').strip()
    try:
        reply = json.loads(text) if text else None
    except json.JSONDecodeError as error:
        raise FabricError(
            'invalid_output',
            f'fabric command {command!r} returned non-JSON '
            f'(exit {completed.returncode}, stderr={completed.stderr[:400]!r})',
        ) from error
    if not isinstance(reply, dict):
        raise FabricError(
            'invalid_output',
            f'fabric command {command!r} returned no JSON object '
            f'(exit {completed.returncode}, stderr={completed.stderr[:400]!r})',
        )
    if completed.returncode != 0 or reply.get('ok') is not True:
        error = reply.get('error') if isinstance(reply.get('error'), dict) else {}
        raise FabricError(
            str(error.get('code') or 'fabric_failed'),
            str(error.get('message') or f'fabric command {command!r} failed'),
            [str(reason) for reason in error.get('reasons') or []],
        )
    return reply


def _with_now(payload: dict[str, Any], now: float | None) -> dict[str, Any]:
    if now is not None:
        payload['now'] = float(now)
    return payload


def build_inventory(projection: dict[str, Any], *, now: float | None = None) -> dict[str, Any]:
    return call('build-inventory', _with_now({'projection': projection}, now))


def validate(inventory: dict[str, Any]) -> dict[str, Any]:
    return call('validate', {'inventory': inventory})


def resource_center(inventory: dict[str, Any], *, now: float | None = None) -> dict[str, Any]:
    return call('resource-center', _with_now({'inventory': inventory}, now))


def resolve_path(
    inventory: dict[str, Any],
    workspace_id: str,
    logical_path: str,
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call(
        'resolve',
        _with_now(
            {
                'inventory': inventory,
                'workspace_id': str(workspace_id),
                'path': str(logical_path),
            },
            now,
        ),
    )
    return reply['resolution']


def resolve_uri(
    inventory: dict[str, Any],
    uri: str,
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call(
        'resolve-uri',
        _with_now({'inventory': inventory, 'uri': str(uri)}, now),
    )
    return reply['resolution']


def place(
    inventory: dict[str, Any],
    request: dict[str, Any],
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call('place', _with_now({'inventory': inventory, 'request': request}, now))
    return reply['decision']


def capabilities(
    inventory: dict[str, Any],
    resource_id: str,
    *,
    path: str | None = None,
    now: float | None = None,
) -> dict[str, Any]:
    payload: dict[str, Any] = {'inventory': inventory, 'resource_id': str(resource_id)}
    if path is not None:
        payload['path'] = str(path)
    return call('capabilities', _with_now(payload, now))


def version_check(
    expected: dict[str, Any] | None,
    current: dict[str, Any] | None,
) -> dict[str, Any]:
    reply = call('version-check', {'expected': expected, 'current': current})
    return reply['state']


def retry_decision(operation: str, outcome: dict[str, Any]) -> dict[str, Any]:
    reply = call('retry', {'operation': str(operation), 'outcome': outcome})
    return reply['decision']


def apply_manifest(manifest: dict[str, Any]) -> dict[str, Any]:
    reply = call('apply-manifest', {'manifest': manifest})
    return reply['manifest']


def apply_delta(
    current: dict[str, Any],
    delta: dict[str, Any],
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call('apply-delta', _with_now({'current': current, 'delta': delta}, now))
    return reply['outcome']


def network_observe(
    incoming: list[dict[str, Any]],
    *,
    existing: list[dict[str, Any]] | None = None,
    now: float | None = None,
) -> dict[str, Any]:
    payload: dict[str, Any] = {'incoming': list(incoming)}
    if existing is not None:
        payload['existing'] = list(existing)
    return call('network-observe', _with_now(payload, now))


def network_topology(inventory: dict[str, Any], *, now: float | None = None) -> dict[str, Any]:
    reply = call('network-topology', _with_now({'inventory': inventory}, now))
    return reply['matrix']


def network_place(
    inventory: dict[str, Any],
    request: dict[str, Any],
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call('network-place', _with_now({'inventory': inventory, 'request': request}, now))
    return reply['decision']


def network_settle_task(
    grants: list[dict[str, Any]],
    task_id: str,
    *,
    reason: str = 'task_cancelled',
) -> dict[str, Any]:
    return call(
        'network-settle-task',
        {'grants': list(grants), 'task_id': str(task_id), 'reason': str(reason)},
    )


def resource_graph(inventory: dict[str, Any], *, now: float | None = None) -> dict[str, Any]:
    reply = call('resource-graph', _with_now({'inventory': inventory}, now))
    return reply['graph']


def joint_place(
    inventory: dict[str, Any],
    request: dict[str, Any],
    *,
    now: float | None = None,
) -> dict[str, Any]:
    reply = call('joint-place', _with_now({'inventory': inventory, 'request': request}, now))
    return reply['decision']


def ssh_parse_discovery(
    node_id: str,
    name: str,
    stdout: str,
    *,
    now: float | None = None,
    ttl_seconds: float | None = None,
) -> dict[str, Any]:
    payload: dict[str, Any] = {
        'node_id': str(node_id),
        'name': str(name),
        'stdout': str(stdout),
    }
    if ttl_seconds is not None:
        payload['ttl_seconds'] = float(ttl_seconds)
    reply = call('ssh-parse-discovery', _with_now(payload, now))
    return reply['manifest']


def ssh_exec(
    access: dict[str, Any],
    *,
    root: str,
    node_id: str,
    resource_id: str,
    filesystem_id: str,
    action: str,
    path: str | None = None,
    pattern: str | None = None,
    command: str | None = None,
    content: str | None = None,
    expected_version: dict[str, Any] | None = None,
    name: str | None = None,
    now: float | None = None,
    ttl_seconds: float | None = None,
    timeout: float = DEFAULT_TIMEOUT_S,
) -> dict[str, Any]:
    payload: dict[str, Any] = {
        'access': access,
        'root': str(root),
        'node_id': str(node_id),
        'resource_id': str(resource_id),
        'filesystem_id': str(filesystem_id),
        'action': str(action),
    }
    if path is not None:
        payload['path'] = str(path)
    if pattern is not None:
        payload['pattern'] = str(pattern)
    if command is not None:
        payload['command'] = str(command)
    if content is not None:
        payload['content'] = str(content)
    if expected_version is not None:
        payload['expected_version'] = expected_version
    if name is not None:
        payload['name'] = str(name)
    if ttl_seconds is not None:
        payload['ttl_seconds'] = float(ttl_seconds)
    return call('ssh-exec', _with_now(payload, now), timeout=timeout)


#: Portable storage CAS namespace for owner-registered SSH hosts, distributed
#: workspaces, resource grants, services and network exports.
FABRIC_CONFIG_NAMESPACE = 'resource_fabric_config'

_CONFIG_LIST_KEYS = (
    'home_roots',
    'ssh_hosts',
    'service_nodes',
    'grants',
    'workspaces',
    'services',
    'network_exports',
    'task_network_grants',
    'ssh_manifests',
)


def empty_owner_config() -> dict[str, Any]:
    return {key: [] for key in _CONFIG_LIST_KEYS}


def _normalize_owner_config(raw: Any) -> dict[str, Any]:
    base = empty_owner_config()
    if not isinstance(raw, dict):
        return base
    for key in _CONFIG_LIST_KEYS:
        val = raw.get(key)
        if isinstance(val, list):
            base[key] = list(val)
    return base


def load_owner_config(owner_id: int | str, *, client=None) -> tuple[dict[str, Any], int]:
    """Read the owner's durable fabric registrations through the storage authority."""
    from lib.identity import require_user_id

    owner = require_user_id(owner_id, context='resource fabric config')
    reader = client
    if reader is None:
        from lib.storage import get_storage_client
        reader = get_storage_client
    row = reader().query('record.get', {'namespace': FABRIC_CONFIG_NAMESPACE, 'key': str(owner)})
    if row is None:
        return empty_owner_config(), 0
    return _normalize_owner_config(row.get('value')), int(row.get('version') or 0)


def save_owner_config(
    owner_id: int | str,
    config: dict[str, Any],
    *,
    expected_version: int | None = None,
    client=None,
) -> tuple[dict[str, Any], int]:
    """Validate via Rust `tofu-fabric` and commit owner fabric config via CAS."""
    import uuid
    from lib.identity import require_user_id

    owner = require_user_id(owner_id, context='resource fabric config')
    normalized = _normalize_owner_config(config)
    # Validate the resulting inventory through the Rust authority before persisting!
    projection = build_owner_projection(owner, config_override=normalized)
    build_inventory(projection)
    reader = client
    if reader is None:
        from lib.storage import get_storage_client
        reader = get_storage_client
    current_version = expected_version
    if current_version is None:
        _, current_version = load_owner_config(owner, client=reader)
    receipt = reader(write=True).command(
        'record.put',
        {
            'namespace': FABRIC_CONFIG_NAMESPACE,
            'key': str(owner),
            'value': normalized,
            'expected_version': int(current_version),
        },
        'resource-fabric:' + uuid.uuid4().hex,
    )
    new_version = int((receipt or {}).get('version') or current_version + 1)
    try:
        from lib.desktop.bridge import _notify_devices_changed
        _notify_devices_changed(str(owner))
    except Exception:
        pass
    return normalized, new_version


def settle_owner_task_grants(
    owner_id: int | str,
    task_id: str,
    *,
    reason: str = 'task_cancelled',
    client=None,
) -> list[str]:
    """Settle all task-scoped network grants for a finished/cancelled task via Rust."""
    if not task_id:
        return []
    config, version = load_owner_config(owner_id, client=client)
    grants = config.get('task_network_grants') or []
    if not any(g.get('task_id') == str(task_id) and not g.get('settled') for g in grants):
        return []
    result = network_settle_task(grants, str(task_id), reason=reason)
    settled_ids = list(result.get('settled_ids') or [])
    if settled_ids:
        config['task_network_grants'] = list(result.get('grants') or grants)
        save_owner_config(owner_id, config, expected_version=version, client=client)
    return settled_ids


def _sanitize_id(raw: str, fallback: str = 'item') -> str:
    cleaned = ''.join(ch if (ch.isalnum() or ch in '_.-') else '-' for ch in str(raw or ''))
    cleaned = cleaned.strip('.-')[:128]
    return cleaned or fallback


def build_owner_projection(
    owner_id: int | str,
    *,
    config_override: dict[str, Any] | None = None,
    home_name: str = 'ToFu Home',
    include_live_routes: bool = True,
    client=None,
) -> dict[str, Any]:
    """Assemble an ephemeral `InventoryProjection` from existing owners (no second registry)."""
    from lib.identity import require_user_id

    owner = require_user_id(owner_id, context='resource fabric projection')
    if config_override is not None:
        config = _normalize_owner_config(config_override)
    else:
        try:
            config, _ = load_owner_config(owner, client=client)
        except Exception:
            config = empty_owner_config()

    native_nodes: list[dict[str, Any]] = []
    manifests: list[dict[str, Any]] = []
    manifest_node_ids: set[str] = set()
    network_observations: list[dict[str, Any]] = []

    try:
        from lib.desktop.bridge import list_agents
        agents = list_agents(user_id=str(owner))
    except Exception:
        agents = []

    for agent in agents:
        agent_id = _sanitize_id(agent.get('agent_id') or '', '')
        if not agent_id:
            continue
        caps = agent.get('capabilities') or {}
        tiers = sorted(k for k, v in caps.items() if v is True and k in ('read', 'write', 'exec', 'gui'))
        roots = []
        for idx, root in enumerate(agent.get('share_roots') or []):
            if isinstance(root, dict) and root.get('path'):
                rname = str(root.get('name') or f'root-{idx}')
                roots.append({
                    'resource_id': _sanitize_id(f'{agent_id}.{rname}', f'{agent_id}.root-{idx}'),
                    'name': rname[:128],
                    'path': str(root['path']),
                    **({'filesystem_id': str(root['filesystem_id'])} if root.get('filesystem_id') else {}),
                    'read_only': bool(root.get('read_only', not caps.get('write', False))),
                    'capabilities': [],
                })
        labels = [str(agent.get('kind') or 'computer')]
        if agent.get('platform'):
            labels.append(str(agent['platform']))
        native_nodes.append({
            'node_id': agent_id,
            'name': str(agent.get('name') or agent_id)[:128],
            'online': bool(agent.get('online')),
            'labels': sorted(set(labels)),
            'roots': roots,
            'model_services': [],
            'compute': [],
            'tiers': tiers or ['read'],
            'read_write': bool(caps.get('write', False)),
        })
        manifest = agent.get('manifest')
        if isinstance(manifest, dict) and manifest.get('schema') == 'tofu.node-manifest/v1':
            m_node = (manifest.get('node') or {}).get('id')
            if m_node == agent_id and m_node not in manifest_node_ids:
                manifests.append(manifest)
                manifest_node_ids.add(m_node)
        for obs in agent.get('network_observations') or []:
            if isinstance(obs, dict) and obs.get('source_node_id') == agent_id:
                network_observations.append(obs)

    for m in config.get('ssh_manifests') or []:
        if isinstance(m, dict) and m.get('schema') == 'tofu.node-manifest/v1':
            m_node = (m.get('node') or {}).get('id')
            if m_node and m_node not in manifest_node_ids:
                manifests.append(m)
                manifest_node_ids.add(m_node)

    if include_live_routes:
        try:
            from lib.network_routes import export_fabric_observations
            network_observations.extend(export_fabric_observations(home_node_id='home'))
        except Exception:
            pass

    # Project existing model_routing v2 connections that declare a fabric `location`.
    home_models: list[dict[str, Any]] = []
    service_nodes_by_id: dict[str, dict[str, Any]] = {
        str(n.get('node_id')): dict(n)
        for n in config.get('service_nodes') or []
        if isinstance(n, dict) and n.get('node_id')
    }
    native_by_id = {n['node_id']: n for n in native_nodes}
    try:
        from lib.model_routing.repository import load_routing_document
        doc = load_routing_document(owner)
        for conn in (doc or {}).get('connections') or []:
            loc = conn.get('location') if isinstance(conn, dict) else None
            if not isinstance(loc, dict):
                continue
            target_node = _sanitize_id(loc.get('node_id') or '', '')
            svc_id = _sanitize_id(loc.get('service_id') or '', '')
            if not target_node or not svc_id:
                continue
            entry = {
                'service_id': svc_id,
                'resource_id': _sanitize_id(f'{target_node}.{svc_id}'),
                'name': svc_id,
                'endpoint_ref': str(conn.get('base_url') or f'connection:{conn.get("connection_id", svc_id)}'),
                'protocols': [str(conn.get('protocol') or 'openai')],
                'models': [],
                'direct': loc.get('transport') == 'direct',
                'health': 'healthy' if conn.get('enabled', True) else 'offline',
            }
            if target_node == 'home':
                home_models.append(entry)
            elif target_node in native_by_id:
                native_by_id[target_node]['model_services'].append(entry)
            else:
                svc_node = service_nodes_by_id.setdefault(target_node, {
                    'node_id': target_node,
                    'name': target_node,
                    'labels': ['model'],
                    'health': 'healthy',
                    'model_services': [],
                    'services': [],
                })
                svc_node.setdefault('model_services', []).append(entry)
    except Exception:
        pass

    return {
        'home': {
            'node_id': 'home',
            'name': home_name,
            'labels': ['home'],
            'roots': list(config.get('home_roots') or []),
            'model_services': home_models,
            'grant_roots': True,
        },
        'native_nodes': native_nodes,
        'ssh_hosts': list(config.get('ssh_hosts') or []),
        'service_nodes': list(service_nodes_by_id.values()),
        'grants': list(config.get('grants') or []),
        'workspaces': list(config.get('workspaces') or []),
        'services': list(config.get('services') or []),
        'manifests': manifests,
        'network_observations': network_observations,
        'network_exports': list(config.get('network_exports') or []),
        'task_network_grants': list(config.get('task_network_grants') or []),
    }


def project_owner_inventory(
    owner_id: int | str,
    *,
    now: float | None = None,
    config_override: dict[str, Any] | None = None,
    client=None,
) -> dict[str, Any]:
    """Build normalized Inventory + ResourceCenter via Rust `tofu-fabric`."""
    projection = build_owner_projection(
        owner_id, config_override=config_override, client=client,
    )
    return build_inventory(projection, now=now)


def check_model_connection_reachability(
    owner_id: int | str,
    connection: dict[str, Any],
    *,
    now: float | None = None,
) -> tuple[bool, str | None]:
    """Check whether a located model_routing connection is reachable via Rust fabric."""
    loc = connection.get('location') if isinstance(connection, dict) else None
    if not isinstance(loc, dict):
        return True, None
    if not available():
        return True, None
    try:
        built = project_owner_inventory(owner_id, now=now)
        inv = built['inventory']
    except Exception:
        return True, None
    node_id = str(loc.get('node_id') or '')
    service_id = str(loc.get('service_id') or '')
    transport = str(loc.get('transport') or 'direct')
    node = next((n for n in inv.get('nodes') or [] if n.get('id') == node_id), None)
    if node is None:
        return False, f'node {node_id} is not registered in resource fabric'
    svc = next(
        (r for r in node.get('resources') or []
         if r.get('kind') == 'model_service'
         and (r.get('model_service') or {}).get('service_id') == service_id),
        None,
    )
    if svc is None:
        return False, f'model service {service_id} not registered on {node_id}'
    if svc.get('health') not in ('healthy', 'degraded'):
        return False, f'model service {service_id} is {svc.get("health")}'
    usable_access = [
        p for p in node.get('access') or []
        if p.get('enabled') and p.get('authorized') and p.get('health') in ('healthy', 'degraded')
    ]
    if transport == 'direct':
        if any(p.get('kind') in ('service', 'local') for p in usable_access):
            return True, None
        return False, f'model service {service_id} has no healthy direct service path'
    if any(p.get('kind') in ('native', 'local') for p in usable_access):
        return True, None
    return False, f'node {node_id} has no usable native path for {service_id}'


def compact_agent_summary(
    owner_id: int | str,
    *,
    workspace_id: str | None = None,
    now: float | None = None,
) -> str:
    """Compact on-demand resource summary for ContextComposer from Rust `resource_center`."""
    if not available():
        return ''
    try:
        built = project_owner_inventory(owner_id, now=now)
    except Exception:
        return ''
    center = built.get('resource_center') or {}
    nodes = center.get('nodes') or []
    workspaces = center.get('workspaces') or []
    exports = center.get('network_exports') or []
    if len(nodes) <= 1 and not workspaces and not exports:
        return ''
    lines = ['\n - Resource Fabric topology (location-transparent execution; Home routes tools to authorized nodes):']
    if workspace_id:
        ws = next((w for w in workspaces if w.get('id') == workspace_id), None)
        if ws:
            binds = ', '.join(
                f"{b['alias']}/ -> {b['node_id']} ({b['mode']})"
                for b in ws.get('bindings') or []
            )
            lines.append(f"   Active distributed workspace {ws.get('name')} ({ws.get('id')}): {binds}")
    for node in sorted(nodes, key=lambda n: n.get('id') or ''):
        status = 'online' if node.get('online') else 'offline'
        access = '/'.join(node.get('access') or [])
        parts = [f"{node.get('name')} ({node.get('id')}): {status}, {access}"]
        runtimes = node.get('runtimes') or []
        if runtimes:
            parts.append('runtimes: ' + ', '.join(runtimes[:6]))
        compute = node.get('compute') or {}
        accs = compute.get('accelerators') or []
        if accs:
            parts.append('accelerators: ' + ', '.join(
                f"{a.get('count', 1)}x {a.get('model') or a.get('kind')}" for a in accs
            ))
        lines.append('   ' + '; '.join(parts))
    authorized_exports = [e for e in exports if e.get('authorized')]
    if authorized_exports:
        lines.append('   Authorized network relays: ' + ', '.join(
            f"{e['target']} via {e['provider_node_id']} ({e['bridge_kind']})"
            for e in authorized_exports[:8]
        ))
    return '\n'.join(lines)


__all__ = [
    'DEFAULT_TIMEOUT_S',
    'FABRIC_CONFIG_NAMESPACE',
    'FabricError',
    'FabricUnavailable',
    'apply_delta',
    'apply_manifest',
    'available',
    'binary_path',
    'build_inventory',
    'build_owner_projection',
    'call',
    'capabilities',
    'check_model_connection_reachability',
    'compact_agent_summary',
    'empty_owner_config',
    'joint_place',
    'load_owner_config',
    'network_observe',
    'network_place',
    'network_settle_task',
    'network_topology',
    'place',
    'project_owner_inventory',
    'resolve_path',
    'resolve_uri',
    'resource_center',
    'resource_graph',
    'retry_decision',
    'save_owner_config',
    'settle_owner_task_grants',
    'ssh_exec',
    'ssh_parse_discovery',
    'validate',
    'version_check',
]
