"""End-to-end integration tests wiring Home Python glue to the Rust `tofu-fabric` authority.

Exercises the real built `tofu-fabric` binary across:
- Bridge v3 manifest / delta / protocol-feature negotiation + legacy node compat
- NetworkRoutes live observation export -> Rust ReachabilityTable & NetworkTopology
- ModelRouting v2 Connection.location + RoutePolicy.location_reachability
- Egress Service Relay via Rust bidirectional `network-place` + task settlement
- Distributed Workspace unified project tools (Local / Native / SSH) + executionLocation
"""

from __future__ import annotations

import pytest

from lib.desktop import bridge, egress, fabric, remote
from lib.model_routing.candidate_compiler import RoutePolicy, compile_candidates
from lib.model_routing.domain import ModelRef, NativeModelSelection
from lib.network_routes import Route, RouteManager, export_fabric_observations

pytestmark = pytest.mark.unit


class _InMemoryRecordClient:
    """Minimal portable record CAS double matching lib.storage.get_storage_client."""

    def __init__(self) -> None:
        self.rows: dict[tuple[str, str], dict] = {}

    def __call__(self, write: bool = False):
        return self

    def query(self, op: str, payload: dict):
        assert op == 'record.get'
        row = self.rows.get((payload['namespace'], payload['key']))
        return dict(row) if row is not None else None

    def command(self, op: str, payload: dict, _receipt_id: str):
        assert op == 'record.put'
        key = (payload['namespace'], payload['key'])
        current = self.rows.get(key)
        cur_ver = int(current['version']) if current else 0
        expected = int(payload.get('expected_version', 0))
        if cur_ver != expected:
            raise ValueError(f'version conflict: {cur_ver} != {expected}')
        new_ver = cur_ver + 1
        self.rows[key] = {'value': payload['value'], 'version': new_ver}
        return {'version': new_ver}


def _sample_manifest(node_id: str, generation: int = 1, boot_id: str = 'boot-1') -> dict:
    return {
        'schema': 'tofu.node-manifest/v1',
        'protocol': {
            'bridge_version': 3,
            'features': {
                'resource_manifest': 1,
                'inventory_delta': 1,
                'network_observation': 1,
                'workspace_binding': 1,
                'service_export': 1,
                'execution_receipt': 1,
            },
        },
        'node': {
            'id': node_id,
            'name': 'GPU Node',
            'kind': 'server',
            'platform': 'linux',
            'architecture': 'x86_64',
            'boot_id': boot_id,
            'home_id': 'home',
        },
        'inventory': {
            'generation': generation,
            'discovery_state': 'complete',
            'discovery_source': 'native',
            'collected_at': 1000.0,
            'ttl_seconds': 300.0,
        },
        'compute': {
            'cpu_cores': 32,
            'memory_gib': 128.0,
            'accelerators': [{'kind': 'gpu', 'model': 'A100', 'count': 2, 'memory_gib_per_device': 80.0}],
        },
        'runtime': {
            'toolchains': {
                'python': {'available': True, 'version': '3.12'},
                'cuda': {'available': True, 'version': '12.4'},
            },
            'shells': ['sh'],
        },
        'network': {
            'connection_kind': 'direct',
            'reachability': [
                {
                    'source_node_id': node_id,
                    'target': 'registered:github',
                    'access_kind': 'native',
                    'protocol': 'https',
                    'state': 'reachable',
                    'evidence_source': 'real_request',
                    'observed_at': 1000.0,
                    'ttl_seconds': 300.0,
                    'revision': 2,
                    'http_status': 200,
                    'latency_ms': 18.0,
                }
            ],
            'exported_services': [],
            'gateway_refs': [],
        },
        'models': [],
        'services': [],
        'capabilities': ['workspace.read', 'workspace.exec'],
        'policy': {
            'network_export': 'declared_only',
            'discovery_scope': 'registered_resources',
        },
    }


@pytest.mark.skipif(fabric.binary_path() is None, reason='tofu-fabric binary not built')
def test_bridge_manifest_delta_resync_and_legacy_compat(monkeypatch):
    monkeypatch.setattr(bridge, '_agents', {})
    monkeypatch.setattr(bridge, '_notify_devices_changed', lambda _owner: None)

    # 1. Legacy node without protocol_features or manifest connects cleanly.
    bridge.register_agent('legacy-1', {'name': 'Old Laptop', 'platform': 'linux'}, user_id='7')
    legacy = next(a for a in bridge.list_agents(user_id='7') if a['agent_id'] == 'legacy-1')
    assert legacy['protocol_features'] == {}
    assert legacy['manifest'] is None
    assert not bridge.agent_needs_manifest_resync('legacy-1', '7')

    # 2. Modern node sends full manifest -> accepted and validated by Rust.
    manifest = _sample_manifest('gpu-node', generation=1, boot_id='boot-a')
    bridge.register_agent(
        'gpu-node',
        {
            'name': 'GPU Node',
            'platform': 'linux',
            'protocol_features': manifest['protocol']['features'],
            'manifest': manifest,
        },
        user_id='7',
    )
    gpu = next(a for a in bridge.list_agents(user_id='7') if a['agent_id'] == 'gpu-node')
    assert gpu['protocol_features']['resource_manifest'] == 1
    assert gpu['manifest']['inventory']['generation'] == 1
    assert not bridge.agent_needs_manifest_resync('gpu-node', '7')

    # 3. Valid incremental delta advances generation to 2.
    delta = {
        'schema': 'tofu.node-manifest-delta/v1',
        'node_id': 'gpu-node',
        'boot_id': 'boot-a',
        'base_generation': 1,
        'generation': 2,
        'collected_at': 1010.0,
        'ttl_seconds': 300.0,
        'capabilities': ['workspace.read', 'workspace.write'],
    }
    bridge.register_agent('gpu-node', {'manifest_delta': delta}, user_id='7')
    gpu = next(a for a in bridge.list_agents(user_id='7') if a['agent_id'] == 'gpu-node')
    assert gpu['manifest']['inventory']['generation'] == 2
    assert not bridge.agent_needs_manifest_resync('gpu-node', '7')

    # 4. Boot-ID change on delta triggers manifest_resync_required.
    gap_delta = {**delta, 'boot_id': 'boot-b', 'base_generation': 2, 'generation': 3, 'collected_at': 1020.0}
    bridge.register_agent('gpu-node', {'manifest_delta': gap_delta}, user_id='7')
    assert bridge.agent_needs_manifest_resync('gpu-node', '7')

    # 5. Secret-bearing manifest is rejected by Rust guard.
    bad = _sample_manifest('bad-node')
    bad['models'] = [{
        'resource_id': 'bad-node.llm',
        'service_id': 'llm',
        'name': 'sk-secret-key-should-fail',
        'protocol': 'openai',
        'authorization': 'required',
    }]
    bridge.register_agent('bad-node', {'manifest': bad}, user_id='7')
    bad_agent = next(a for a in bridge.list_agents(user_id='7') if a['agent_id'] == 'bad-node')
    assert bad_agent['manifest'] is None


@pytest.mark.skipif(fabric.binary_path() is None, reason='tofu-fabric binary not built')
def test_network_routes_observations_feed_rust_topology():
    rm = RouteManager()
    direct = Route(route_id='direct', label='direct', mode='direct')
    rm.report('https://api.github.com/repos', direct, ok=True, latency_ms=22.4)
    rm.report('https://blocked.example.com/v1', direct, ok=False, failure_kind='policy_blocked')
    exported = export_fabric_observations(home_node_id='home', route_manager=rm)
    by_target = {obs['target']: obs for obs in exported}
    assert by_target['https://api.github.com:443']['state'] == 'reachable'
    assert by_target['https://api.github.com:443']['evidence_source'] == 'real_request'
    assert by_target['https://blocked.example.com:443']['state'] == 'policy_denied'

    merged = fabric.network_observe(exported)
    assert merged['applied'] == len(exported)


@pytest.mark.skipif(fabric.binary_path() is None, reason='tofu-fabric binary not built')
def test_owner_config_projection_graph_and_task_settlement(monkeypatch):
    store = _InMemoryRecordClient()
    monkeypatch.setattr(bridge, '_agents', {})
    monkeypatch.setattr(bridge, '_notify_devices_changed', lambda _owner: None)
    manifest = _sample_manifest('overseas-b')
    bridge.register_agent(
        'overseas-b',
        {
            'name': 'Overseas Relay',
            'platform': 'linux',
            'capabilities': {'read': True, 'egress': True},
            'manifest': manifest,
        },
        user_id='7',
    )

    cfg = fabric.empty_owner_config()
    cfg['ssh_hosts'] = [{
        'node_id': 'backend-ssh',
        'name': 'Backend SSH',
        'online': True,
        'labels': ['linux', 'backend'],
        'ssh': {
            'host': 'backend.internal',
            'port': 22,
            'user': 'dev',
            'known_hosts': '/home/dev/.ssh/known_hosts',
            'host_key_sha256': 'SHA256:abcdef123456',
            'connect_timeout_s': 15,
        },
        'roots': [{
            'resource_id': 'backend',
            'name': 'backend',
            'path': '/srv/backend',
            'filesystem_id': 'fs-backend',
            'read_only': False,
            'capabilities': ['workspace.exec'],
        }],
        'read_write': True,
    }]
    cfg['grants'] = [{
        'id': 'g-backend',
        'node_id': 'backend-ssh',
        'resource_id': 'backend',
        'capabilities': ['workspace.read', 'workspace.write', 'workspace.exec'],
        'path_prefix': '',
        'revoked': False,
    }]
    cfg['workspaces'] = [{
        'id': 'myproject',
        'name': 'MyProject',
        'bindings': [{
            'alias': 'backend',
            'node_id': 'backend-ssh',
            'resource_id': 'backend',
            'mode': 'read_write',
            'primary': True,
        }],
        'default_policy': 'workspace_affinity',
    }]
    cfg['network_exports'] = [{
        'id': 'exp-gh',
        'provider_node_id': 'overseas-b',
        'owner_home_id': 'home',
        'bridge_kind': 'task_scoped_egress',
        'target': 'registered:github',
        'service_scope': 'repo.read',
        'protocol': 'https',
        'home_allowed': True,
        'node_exported': True,
        'resource_allowed': True,
        'allowed_consumers': ['backend-ssh'],
        'max_hops': 1,
        'data_policy': {'allow_source_egress': False, 'max_classification': 'public'},
        'revoked': False,
    }]
    cfg['task_network_grants'] = [{
        'id': 'tg-1',
        'task_id': 'task-99',
        'export_id': 'exp-gh',
        'consumer_node_id': 'backend-ssh',
        'provider_node_id': 'overseas-b',
        'target': 'registered:github',
        'bridge_kind': 'task_scoped_egress',
        'granted_at': 990.0,
        'expires_at': 5000.0,
        'revoked': False,
        'settled': False,
        'data_policy': {'allow_source_egress': False, 'max_classification': 'public'},
    }]

    saved, rev = fabric.save_owner_config(7, cfg, client=store)
    assert rev == 1
    assert saved['workspaces'][0]['id'] == 'myproject'

    built = fabric.project_owner_inventory(7, now=1010.0, client=store)
    inv = built['inventory']
    graph = fabric.resource_graph(inv, now=1010.0)
    assert graph['schema'] == 'tofu.resource-graph/v1'
    assert any(e['kind'] == 'exports' and e['authorized'] for e in graph['edges'])

    # Network placement succeeds while task grant is active.
    decision = fabric.network_place(
        inv,
        {
            'task_id': 'task-99',
            'consumer_node_id': 'backend-ssh',
            'home_id': 'home',
            'target': 'registered:github',
            'protocol': 'https',
            'configured_proxy_available': False,
            'data_classification': 'public',
            'requires_source_egress': False,
        },
        now=1010.0,
    )
    assert decision['provider_node_id'] == 'overseas-b'
    assert decision['mode'] == 'task_scoped_egress'

    # Settling task grants revokes access immediately.
    settled = fabric.settle_owner_task_grants(7, 'task-99', reason='task_cancelled', client=store)
    assert settled == ['tg-1']
    built_after = fabric.project_owner_inventory(7, now=1015.0, client=store)
    with pytest.raises(fabric.FabricError) as caught:
        fabric.network_place(
            built_after['inventory'],
            {
                'task_id': 'task-99',
                'consumer_node_id': 'backend-ssh',
                'home_id': 'home',
                'target': 'registered:github',
                'protocol': 'https',
                'configured_proxy_available': False,
                'data_classification': 'public',
                'requires_source_egress': False,
            },
            now=1015.0,
        )
    assert caught.value.code == 'policy_denied'


def test_model_routing_connection_location_reachability_filter():
    doc = {
        'contract_version': 'tofu.model-routing/v2',
        'revision': 1,
        'creators': [{'creator_id': 'openai', 'name': 'OpenAI'}],
        'models': [{
            'creator_id': 'openai',
            'model_id': 'gpt-5',
            'display_name': 'GPT-5',
            'capabilities': ['text'],
            'context_window': 128000,
            'quality_rank': 90,
            'registration_state': 'ready',
            'inference_profile': {'reasoning': {'support': 'unsupported'}},
        }],
        'providers': [{'provider_id': 'remote_a', 'name': 'Remote A', 'scope': 'owner'}],
        'provider_accesses': [{
            'provider_access_id': 'pa-1',
            'provider_id': 'remote_a',
            'label': 'Node A',
            'enabled': True,
            'quota_policy': {},
        }],
        'connections': [
            {
                'connection_id': 'conn-down',
                'provider_access_id': 'pa-1',
                'base_url': 'http://127.0.0.1:8000/v1',
                'protocol': 'openai',
                'enabled': True,
                'priority': 10,
                'extra_headers': {},
                'location': {'node_id': 'gpu-offline', 'service_id': 'llm-a', 'transport': 'node_service'},
            },
            {
                'connection_id': 'conn-up',
                'provider_access_id': 'pa-1',
                'base_url': 'https://model.example.com/v1',
                'protocol': 'openai',
                'enabled': True,
                'priority': 20,
                'extra_headers': {},
                'location': {'node_id': 'model-server', 'service_id': 'llm-b', 'transport': 'direct'},
            },
        ],
        'credentials': [{
            'credential_id': 'cred-1',
            'provider_access_id': 'pa-1',
            'kind': 'api_key',
            'label': 'API Key',
            'secret_reference': 'vault:cred-1',
            'enabled': True,
            'quota_policy': {},
            'authorization': {
                'connection_ids': ['conn-down', 'conn-up'],
                'models': [{'creator_id': 'openai', 'model_id': 'gpt-5'}],
            },
        }],
        'offerings': [{
            'offering_id': 'off-1',
            'provider_access_id': 'pa-1',
            'identity_state': 'confirmed',
            'model': {'creator_id': 'openai', 'model_id': 'gpt-5'},
            'capabilities': ['text'],
            'context_window': 128000,
            'enabled': True,
            'priority': 10,
        }],
        'deployments': [
            {
                'deployment_id': 'dep-down',
                'offering_id': 'off-1',
                'connection_id': 'conn-down',
                'wire_model_id': 'gpt-5-node-a',
                'priority': 10,
                'identity_confidence': 'high',
                'probe_status': 'passed',
            },
            {
                'deployment_id': 'dep-up',
                'offering_id': 'off-1',
                'connection_id': 'conn-up',
                'wire_model_id': 'gpt-5-node-b',
                'priority': 20,
                'identity_confidence': 'high',
                'probe_status': 'passed',
            },
        ],
    }
    rejections: dict[str, int] = {}
    candidates = compile_candidates(
        doc,
        NativeModelSelection(model=ModelRef('openai', 'gpt-5'), provider_offering=None),
        policy=RoutePolicy(
            location_reachability=lambda conn: (
                (conn.get('location') or {}).get('node_id') == 'model-server',
                'node offline',
            ),
        ),
        rejections=rejections,
    )
    assert [c.connection['connection_id'] for c in candidates] == ['conn-up']
    assert rejections.get('remote_model_service_unreachable') == 1


def test_parse_distributed_workspace_pseudo_path():
    assert remote.parse_workspace_path('workspace:myproject') == 'myproject'
    assert remote.parse_workspace_path('/srv/local') is None
    assert remote.distributed_workspace_binding({'projectPath': 'workspace:myproject'}) == {
        'workspace_id': 'myproject',
    }
    assert remote.distributed_workspace_binding({'distributed_workspace': {'workspace_id': 'ws-1'}}) == {
        'workspace_id': 'ws-1',
    }


@pytest.mark.skipif(fabric.binary_path() is None, reason='tofu-fabric binary not built')
def test_egress_service_relay_honors_rust_placement(monkeypatch):
    monkeypatch.setattr(
        fabric,
        'project_owner_inventory',
        lambda _uid: {'inventory': {'home': {'node_id': 'home', 'name': 'Home'}, 'nodes': []}},
    )
    monkeypatch.setattr(
        fabric,
        'network_place',
        lambda _inv, _req: {
            'mode': 'service_relay',
            'provider_node_id': 'overseas-b',
            'export_id': 'exp-1',
            'target': 'registered:github',
            'reachability_state': 'reachable',
            'hops': 1,
            'reasons': ['authorized'],
        },
    )
    captured = {}

    def _fake_egress(url, **kwargs):
        captured['url'] = url
        captured.update(kwargs)
        return egress.EgressResponse(200, {'content-type': 'application/json'}, b'{"ok":true}')

    monkeypatch.setattr(egress, 'egress_http', _fake_egress)
    resp, decision = egress.service_relay_request(
        7,
        'gpu-c',
        'registered:github',
        'https://api.github.com/repos/rangehow/ToFu',
    )
    assert resp.status_code == 200
    assert decision['provider_node_id'] == 'overseas-b'
    assert captured['agent_id'] == 'overseas-b'
    assert captured['target'] == 'node_service'


@pytest.mark.skipif(fabric.binary_path() is None, reason='tofu-fabric binary not built')
def test_distributed_workspace_tool_routes_local_and_ssh_with_execution_location(tmp_path, monkeypatch):
    from lib.tasks_pkg.handlers import project as project_handler

    docs_dir = tmp_path / 'docs'
    docs_dir.mkdir()
    (docs_dir / 'README.md').write_text('hello distributed world\n', encoding='utf-8')

    store = _InMemoryRecordClient()
    monkeypatch.setattr(bridge, '_agents', {})
    monkeypatch.setattr(bridge, '_notify_devices_changed', lambda _owner: None)
    cfg = fabric.empty_owner_config()
    cfg['home_roots'] = [{
        'resource_id': 'home.docs',
        'name': 'docs',
        'path': str(docs_dir),
        'filesystem_id': 'fs-home-docs',
        'read_only': False,
        'capabilities': [],
    }]
    cfg['ssh_hosts'] = [{
        'node_id': 'backend-ssh',
        'name': 'Backend SSH',
        'online': True,
        'labels': ['linux'],
        'ssh': {
            'host': 'backend.internal',
            'port': 22,
            'user': 'dev',
            'known_hosts': '/home/dev/.ssh/known_hosts',
            'host_key_sha256': 'SHA256:abcdef123456',
            'connect_timeout_s': 15,
        },
        'roots': [{
            'resource_id': 'backend',
            'name': 'backend',
            'path': '/srv/backend',
            'filesystem_id': 'fs-backend',
            'read_only': False,
            'capabilities': ['workspace.exec'],
        }],
        'read_write': True,
    }]
    cfg['grants'] = [{
        'id': 'g-backend',
        'node_id': 'backend-ssh',
        'resource_id': 'backend',
        'capabilities': ['workspace.read', 'workspace.write', 'workspace.exec'],
        'path_prefix': '',
        'revoked': False,
    }]
    cfg['workspaces'] = [{
        'id': 'myproject',
        'name': 'MyProject',
        'bindings': [
            {
                'alias': 'docs',
                'node_id': 'home',
                'resource_id': 'home.docs',
                'mode': 'read_write',
                'primary': True,
            },
            {
                'alias': 'backend',
                'node_id': 'backend-ssh',
                'resource_id': 'backend',
                'mode': 'read_write',
                'primary': False,
            },
        ],
        'default_policy': 'workspace_affinity',
    }]
    fabric.save_owner_config(7, cfg, client=store)
    monkeypatch.setattr(
        fabric,
        'project_owner_inventory',
        lambda owner, **_kw: fabric.build_inventory(
            fabric.build_owner_projection(owner, client=store), now=1010.0,
        ),
    )

    finalized: list[dict] = []
    monkeypatch.setattr(
        project_handler,
        '_finalize_tool_round',
        lambda _task, _rn, _entry, metas, status='done': finalized.append({'metas': metas, 'status': status}),
    )

    # 1. Local alias reads directly from Home's local filesystem.
    task = {'id': 'task-dw-1', 'convId': 'conv-1', '_userId': '7'}
    _, text, _ = project_handler._execute_distributed_workspace_tool(
        task, 'read_files', 'tc-1', {'reads': [{'path': 'docs/README.md'}]}, 1, {}, {}, {'workspace_id': 'myproject'},
    )
    assert 'hello distributed world' in text
    assert finalized[-1]['metas'][0]['executionLocation']['nodeId'] == 'home'
    assert finalized[-1]['metas'][0]['executionLocation']['accessKind'] == 'local'

    # 2. SSH alias dispatches through Rust `fabric.ssh_exec`, records version, and flags unknown write honestly.
    ssh_calls: list[dict] = []

    def _fake_ssh_exec(access, **kwargs):
        ssh_calls.append({'access': access, **kwargs})
        if kwargs['action'] == 'read':
            return {
                'ok': True,
                'content': 'def handler(): return 1\n',
                'version': {
                    'node_id': 'backend-ssh',
                    'resource_id': 'backend',
                    'filesystem_id': 'fs-backend',
                    'relative': 'src/api.py',
                    'size': 24,
                    'mtime_ms': 1000000,
                    'content_sha256': 'a' * 64,
                    'authority': 'ssh',
                },
            }
        raise fabric.FabricError('version_unknown', 'ssh reply lost mid-write')

    monkeypatch.setattr(fabric, 'ssh_exec', _fake_ssh_exec)
    _, ssh_text, _ = project_handler._execute_distributed_workspace_tool(
        task, 'read_files', 'tc-2', {'paths': ['backend/src/api.py']}, 2, {}, {}, {'workspace_id': 'myproject'},
    )
    assert 'def handler(): return 1' in ssh_text
    assert finalized[-1]['metas'][0]['executionLocation']['nodeId'] == 'backend-ssh'
    assert finalized[-1]['metas'][0]['executionLocation']['accessKind'] == 'ssh'

    _, write_text, _ = project_handler._execute_distributed_workspace_tool(
        task, 'write_file', 'tc-3', {'path': 'backend/src/api.py', 'content': 'def handler(): return 2\n'},
        3, {}, {}, {'workspace_id': 'myproject'},
    )
    assert 'action=reconcile' in write_text
    assert finalized[-1]['status'] == 'error'
    assert finalized[-1]['metas'][0]['badge'] == 'reconcile required'
    # The cached version from read_files travelled to write_file for conflict protection!
    assert ssh_calls[-1]['expected_version']['content_sha256'] == 'a' * 64

