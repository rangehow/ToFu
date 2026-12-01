"""D3: per-owner MCP bridges and config — no cross-owner visibility."""
from __future__ import annotations

import json
import threading
from concurrent.futures import ThreadPoolExecutor

import pytest

from lib.mcp.rust_host import BINARY_ENV, RustMCPBridge
from tests.mcp_protocol.rust_parity_support import mcp_host_binary as mcp_host_binary  # noqa: F401

pytestmark = pytest.mark.unit


@pytest.fixture(autouse=True)
def clean_bridge_registry(monkeypatch, mcp_host_binary):
    import lib.mcp.client as client
    monkeypatch.setenv(BINARY_ENV, mcp_host_binary)
    saved = dict(client._bridges)
    client._bridges.clear()
    try:
        yield
    finally:
        client.disconnect_all_bridges()
        client._bridges.clear()
        client._bridges.update(saved)


class _StubHost:
    """In-process stub for ``RustMCPHost`` when testing high owner counts or fault injection."""

    def __init__(self, binary, *, env=None, callbacks=None):
        self.binary = binary
        self.callbacks = callbacks
        self.configured = False
        self.closed = False
        self.calls: list[tuple[str, dict | None]] = []

    def call(self, method: str, params=None, timeout=None):
        self.calls.append((method, params))
        if method == 'configure':
            self.configured = True
        return None

    def close(self, timeout=10.0):
        self.closed = True
        return 0


def test_bridge_instances_are_per_owner_and_reused():
    from lib.mcp.client import get_bridge
    one, two = get_bridge(1), get_bridge(2)
    assert isinstance(one, RustMCPBridge) and isinstance(two, RustMCPBridge)
    assert one is not two
    assert get_bridge(1) is one  # same owner, same bridge
    assert one._owner_user_id == 1 and two._owner_user_id == 2
    with pytest.raises(ValueError):
        get_bridge(None)
    with pytest.raises(ValueError):
        get_bridge(0)
    with pytest.raises(ValueError):
        get_bridge(True)


def test_registry_retains_all_owners_without_evicting_live_or_stopped_bridges(monkeypatch):
    import lib.mcp.client as client
    from lib.mcp import rust_host
    monkeypatch.setattr(rust_host, 'RustMCPHost', _StubHost)
    bridges = [client.get_bridge(uid) for uid in range(1, 129)]
    assert len(client._bridges) == 128
    for uid, bridge in enumerate(bridges, 1):
        assert isinstance(bridge, RustMCPBridge)
        assert client.get_bridge(uid) is bridge and not bridge._retired
    client.disconnect_all_bridges()
    assert client._bridges == {}
    assert all(bridge._host.closed for bridge in bridges)


def test_per_owner_config_isolates_servers(tmp_path, monkeypatch):
    from lib.mcp import config as mcp_config
    monkeypatch.setattr(mcp_config, '_CONFIG_DIR', str(tmp_path))
    mcp_config.upsert_server('hop', {'enabled': True, 'command': 'hop-mcp'},
                             user_id=1)
    mcp_config.upsert_server('other', {'enabled': True, 'command': 'x'},
                             user_id=2)
    assert set(mcp_config.load_mcp_config(user_id=1)) == {'hop'}
    assert set(mcp_config.load_mcp_config(user_id=2)) == {'other'}
    assert mcp_config.list_configured_owners() == [1, 2]
    with pytest.raises(ValueError):
        mcp_config.upsert_server('bad', {}, user_id=0)


def test_legacy_config_migrates_once_into_owner_namespace(tmp_path,
                                                          monkeypatch):
    from lib.mcp import config as mcp_config
    monkeypatch.setattr(mcp_config, '_CONFIG_DIR', str(tmp_path))
    legacy = tmp_path / mcp_config.MCP_CONFIG_FILENAME
    legacy.write_text(json.dumps({'hop': {'enabled': True}}), encoding='utf-8')
    assert mcp_config.load_mcp_config(user_id=7) == {}
    assert mcp_config.migrate_legacy_config(user_id=7) is True
    assert set(mcp_config.load_mcp_config(user_id=7)) == {'hop'}
    owner_file = tmp_path / 'mcp_servers' / '7.json'
    assert owner_file.exists()
    # Second load does not clobber owner-side edits.
    mcp_config.upsert_server('extra', {'enabled': True}, user_id=7)
    assert set(mcp_config.load_mcp_config(user_id=7)) == {'hop', 'extra'}
    # Legacy file itself is never mutated by migration.
    assert json.loads(legacy.read_text()) == {'hop': {'enabled': True}}
    assert mcp_config.load_mcp_config(user_id=8) == {}
    with pytest.raises(PermissionError):
        mcp_config.migrate_legacy_config(user_id=8)


def test_mcp_build_fails_closed_without_owner():
    from lib.tools.registry._build import _build_mcp
    from lib.tools.registry._spec import ToolContext
    ctx = ToolContext(
        cfg={'mcpEnabled': True}, task_id='t', project_path='',
        project_enabled=False, search_mode='off', search_enabled=False,
        fetch_enabled=False, code_exec_enabled=False, browser_enabled=False,
        desktop_enabled=False, owner_user_id=0)
    assert _build_mcp(ctx) == []


def test_resolver_mcp_fallback_uses_only_the_task_owner(store=None):
    import lib.mcp.client as client
    from lib.tasks_pkg.executor._resolver import resolver_for

    class Bridge:
        def __init__(self, tools):
            self._tools = tools

        def is_mcp_tool(self, name):
            return name in self._tools

        def disconnect_all(self):
            pass

    client._bridges[1] = Bridge({'mcp__hop__submit'})
    client._bridges[2] = Bridge({'mcp__other__tool'})
    from lib.mcp.types import MCP_TOOL_PREFIX
    assert MCP_TOOL_PREFIX == 'mcp__'
    resolver = resolver_for({'_userId': 1},
                            registry=type('R', (), {'lookup': staticmethod(
                                lambda n, r=None: None)})())
    handler = resolver.lookup('mcp__hop__submit')
    assert handler is not None  # owner's own server resolves
    assert resolver.lookup('mcp__other__tool') is None  # another owner's
    foreign = resolver_for({'_userId': 0},
                           registry=type('R', (), {'lookup': staticmethod(
                               lambda n, r=None: None)})())
    assert foreign.lookup('mcp__hop__submit') is None  # no owner, closed


def test_active_owner_bridge_cannot_block_an_independent_owner():
    import lib.mcp.client as client
    original = client.get_bridge(7)
    original._registry_in_use = True
    other = client.get_bridge(8)
    assert client._bridges == {7: original, 8: other}
    assert not original._retired
    original._registry_in_use = False


def test_explicitly_retired_bridge_cannot_start_transport():
    import lib.mcp.client as client
    old = client.get_bridge(7)
    old._retired = True
    client.get_bridge(8)
    with pytest.raises(RuntimeError, match='retired'):
        old.connect_server('srv', {'command': 'unused'})
    with pytest.raises(RuntimeError, match='retired'):
        old.call_tool('mcp__srv__tool', {})
    with pytest.raises(RuntimeError, match='retired'):
        old.connect_all()


def test_parallel_get_bridge_creates_one_host_per_owner(monkeypatch):
    import lib.mcp.client as client
    from lib.mcp import rust_host
    created = []
    real_host = rust_host.RustMCPHost

    def counting_host(*args, **kwargs):
        host = real_host(*args, **kwargs)
        created.append(host)
        return host

    monkeypatch.setattr(rust_host, 'RustMCPHost', counting_host)
    gate = threading.Barrier(4)

    def acquire():
        gate.wait(timeout=5)
        return client.get_bridge(7)

    with ThreadPoolExecutor(max_workers=4) as pool:
        bridges = list(pool.map(lambda _: acquire(), range(4)))
    assert len({id(b) for b in bridges}) == 1
    assert len(created) == 1
    assert isinstance(bridges[0], RustMCPBridge)


def test_shutdown_only_disconnects_existing_owners(monkeypatch):
    import lib.mcp.client as client
    one, two = client.get_bridge(1), client.get_bridge(2)
    calls = []

    def fail():
        calls.append(1)
        raise RuntimeError('injected teardown failure')

    monkeypatch.setattr(one, 'disconnect_all', fail)
    monkeypatch.setattr(two, 'disconnect_all', lambda: calls.append(2))
    client.disconnect_all_bridges()
    client.disconnect_all_bridges()
    assert calls == [1, 2]
    assert client._bridges == {}
    assert one._retired and two._retired


def test_legacy_claim_survives_copy_failure_and_preserves_owner_edits(tmp_path, monkeypatch):
    from lib.mcp import config
    monkeypatch.setattr(config, '_CONFIG_DIR', str(tmp_path))
    (tmp_path / config.MCP_CONFIG_FILENAME).write_text('{"legacy": {}}')
    update = config.update_json_atomic

    def fail_copy(path, *args, **kwargs):
        if str(path).endswith('/7.json'):
            raise OSError('injected disk failure')
        return update(path, *args, **kwargs)

    monkeypatch.setattr(config, 'update_json_atomic', fail_copy)
    with pytest.raises(OSError, match='disk failure'):
        config.migrate_legacy_config(user_id=7)
    with pytest.raises(PermissionError):
        config.migrate_legacy_config(user_id=8)
    monkeypatch.setattr(config, 'update_json_atomic', update)
    assert config.migrate_legacy_config(user_id=7)
    config.save_mcp_config({}, user_id=7)
    assert not config.migrate_legacy_config(user_id=7)
    assert config.load_mcp_config(user_id=7) == {}


@pytest.mark.parametrize('raw', ['0', 'bad', '999999', '1'])
def test_retired_registry_setting_cannot_refuse_or_evict_owner_bridges(monkeypatch, raw):
    import lib.mcp.client as client
    from lib.mcp import rust_host
    monkeypatch.setattr(rust_host, 'RustMCPHost', _StubHost)
    monkeypatch.setenv('TOFU_MCP_OWNER_BRIDGE_CAPACITY', raw)
    bridges = [client.get_bridge(owner) for owner in range(1, 17)]
    assert len(client._bridges) == 16 and all(not bridge._retired for bridge in bridges)


def test_http_crud_uses_authenticated_owner_and_redacts_credentials(tmp_path, monkeypatch):
    import asyncio
    from quart import g, request
    from lib.api_keys import AuthContext
    from lib.app.app_factory import create_base_app
    from lib.mcp import config
    from routes.api_v1.mcp import api_v1_mcp_bp
    monkeypatch.setattr(config, '_CONFIG_DIR', str(tmp_path))
    app = create_base_app(__name__, {'TESTING': True})

    @app.before_request
    async def authenticated_fixture():
        g.auth_ctx = AuthContext(key_id='test', scopes=frozenset({'admin'}),
                                 owner_user_id=int(request.headers['X-Test-Owner']))
        g.rate_decision = None

    app.register_blueprint(api_v1_mcp_bp)

    async def exercise():
        http = app.test_client()
        for owner in (7, 8):
            response = await http.post('/api/v1/mcp/servers',
                headers={'X-Test-Owner': str(owner)},
                json={'name': 'same-name', 'command': 'unused',
                      'description': f'owner-{owner}',
                      'env': {'TOKEN': f'private-{owner}'}})
            assert response.status_code == 200
        for owner in (7, 8):
            response = await http.get('/api/v1/mcp/servers',
                                     headers={'X-Test-Owner': str(owner)})
            assert response.status_code == 200
            body = await response.get_json()
            blob = json.dumps(body)
            assert f'owner-{owner}' in blob
            assert f'owner-{15-owner}' not in blob
            assert 'private-' not in blob
        response = await http.delete('/api/v1/mcp/servers/same-name',
                                     headers={'X-Test-Owner': '7'})
        assert response.status_code == 200
        assert config.load_mcp_config(user_id=7) == {}
        assert config.load_mcp_config(user_id=8)['same-name']['env']['TOKEN'] == 'private-8'

    asyncio.run(exercise())


@pytest.mark.parametrize('fault', ['spawn_error', 'configure_error'])
def test_failed_host_start_rolls_back_without_retiring_other_owners(monkeypatch, fault):
    import lib.mcp.client as client
    from lib.mcp import rust_host
    created: list[_StubHost] = []
    fail_once = {'active': True}

    class _FaultyHost(_StubHost):
        def __init__(self, *args, **kwargs):
            if fault == 'spawn_error' and fail_once['active']:
                fail_once['active'] = False
                raise OSError('injected host spawn failure')
            super().__init__(*args, **kwargs)
            created.append(self)

        def call(self, method, params=None, timeout=None):
            if fault == 'configure_error' and method == 'configure' and fail_once['active']:
                fail_once['active'] = False
                raise RuntimeError('injected host configure failure')
            return super().call(method, params, timeout)

    monkeypatch.setattr(rust_host, 'RustMCPHost', _FaultyHost)
    with pytest.raises((OSError, RuntimeError)):
        client.get_bridge(7)
    assert 7 not in client._bridges
    if fault == 'configure_error':
        assert len(created) == 1 and created[0].closed
    other = client.get_bridge(8)
    assert other._owner_user_id == 8
    recovered = client.get_bridge(7)
    assert recovered._owner_user_id == 7 and not recovered._retired


def test_stopping_owner_bridge_refuses_replacement_without_blocking_other_owners(monkeypatch):
    import lib.mcp.client as client
    from lib.mcp import rust_host
    monkeypatch.setattr(rust_host, 'RustMCPHost', _StubHost)
    bridge = client.get_bridge(7)
    bridge._retired = True
    bridge._registry_in_use = True
    with pytest.raises(RuntimeError, match='still stopping'):
        client.get_bridge(7)
    assert client.get_bridge(8)._owner_user_id == 8
    assert client._bridges[7] is bridge
    # Once the stopping bridge releases its in-use flag, replacement closes and swaps it.
    bridge._registry_in_use = False
    replacement = client.get_bridge(7)
    assert replacement is not bridge
    assert bridge._host.closed
    assert client._bridges[7] is replacement
