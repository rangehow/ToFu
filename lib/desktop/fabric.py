"""Thin JSON boundary to the Rust resource-fabric authority."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
from typing import Any

from serverctl_pkg._rust_bridge import call as _rust_call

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


FABRIC_CONFIG_NAMESPACE = 'resource_fabric_config'
_CONFIG_LIST_KEYS = (
    'home_roots', 'ssh_hosts', 'service_nodes', 'grants', 'workspaces',
    'services', 'network_exports', 'task_network_grants', 'ssh_manifests',
)


def empty_owner_config() -> dict[str, Any]:
    return _rust_call('desktop_fabric_empty_config', {})


def _normalize_owner_config(raw: Any) -> dict[str, Any]:
    return _rust_call('desktop_fabric_normalize_config', {'raw': raw}, sanitize=True)


def load_owner_config(owner_id: int | str, *, client=None) -> tuple[dict[str, Any], int]:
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
    import uuid
    from lib.identity import require_user_id

    owner = require_user_id(owner_id, context='resource fabric config')
    normalized = _normalize_owner_config(config)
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
    return _rust_call('desktop_fabric_sanitize_id', {
        'raw': '' if raw is None else str(raw), 'fallback': fallback,
    })


def build_owner_projection(
    owner_id: int | str,
    *,
    config_override: dict[str, Any] | None = None,
    home_name: str = 'ToFu Home',
    include_live_routes: bool = True,
    client=None,
) -> dict[str, Any]:
    from lib.identity import require_user_id

    owner = require_user_id(owner_id, context='resource fabric projection')
    if config_override is not None:
        config = config_override
    else:
        try:
            config, _ = load_owner_config(owner, client=client)
        except Exception:
            config = {}
    try:
        from lib.desktop.bridge import list_agents
        agents = list_agents(user_id=str(owner))
    except Exception:
        agents = []
    live_observations = []
    if include_live_routes:
        try:
            from lib.network_routes import export_fabric_observations
            live_observations = list(export_fabric_observations(home_node_id='home'))
        except Exception:
            pass
    routing_connections = []
    try:
        from lib.model_routing.repository import load_routing_document
        doc = load_routing_document(owner)
        routing_connections = list((doc or {}).get('connections') or [])
    except Exception:
        pass
    return _rust_call('desktop_fabric_build_owner_projection', {
        'config': config,
        'agents': agents,
        'live_observations': live_observations,
        'routing_connections': routing_connections,
        'home_name': home_name,
    }, sanitize=True)


def project_owner_inventory(
    owner_id: int | str,
    *,
    now: float | None = None,
    config_override: dict[str, Any] | None = None,
    client=None,
) -> dict[str, Any]:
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
    loc = connection.get('location') if isinstance(connection, dict) else None
    if not isinstance(loc, dict) or not available():
        return True, None
    try:
        inv = project_owner_inventory(owner_id, now=now)['inventory']
    except Exception:
        return True, None
    res = _rust_call('desktop_fabric_check_reachability', {
        'inventory': inv, 'location': loc,
    }, sanitize=True)
    return res['reachable'], res['reason']


def compact_agent_summary(
    owner_id: int | str,
    *,
    workspace_id: str | None = None,
    now: float | None = None,
) -> str:
    if not available():
        return ''
    try:
        built = project_owner_inventory(owner_id, now=now)
    except Exception:
        return ''
    return _rust_call('desktop_fabric_compact_summary', {
        'resource_center': built.get('resource_center') or {},
        'workspace_id': workspace_id,
    }, sanitize=True)


__all__ = [
    'DEFAULT_TIMEOUT_S', 'FABRIC_CONFIG_NAMESPACE', 'FabricError', 'FabricUnavailable',
    'apply_delta', 'apply_manifest', 'available', 'binary_path', 'build_inventory',
    'build_owner_projection', 'call', 'capabilities', 'check_model_connection_reachability',
    'compact_agent_summary', 'empty_owner_config', 'joint_place', 'load_owner_config',
    'network_observe', 'network_place', 'network_settle_task', 'network_topology',
    'place', 'project_owner_inventory', 'resolve_path', 'resolve_uri', 'resource_center',
    'resource_graph', 'retry_decision', 'save_owner_config', 'settle_owner_task_grants',
    'ssh_exec', 'ssh_parse_discovery', 'validate', 'version_check',
]
