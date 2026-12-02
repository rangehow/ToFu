"""One Rust desktop node, two disposable loopback protocol fixtures.

Services are synthetic; pairing, frame construction, polling, status
interpretation and reconnect use production owners (``RustNodeLinks`` +
compiled Rust ``tofu-node``). This is not native installation or full-server
authentication. No command or browser relay runs.
"""
from __future__ import annotations

import contextlib
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

pytestmark = pytest.mark.unit


def _wait_for(predicate, timeout: float = 15.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        threading.Event().wait(0.02)
    return False


@contextlib.contextmanager
def _service(identity: str):
    state = {'pairings': 0, 'polls': 0, 'nodes': {}, 'credential': 'fixture-' + identity,
             'available': True, 'drop': False, 'errors': [],
             'seen_credentials': [], 'last_seen': {}}
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def answer(self, status, body):
            data = json.dumps(body).encode()
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_POST(self):  # noqa: N802
            body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            with lock:
                if self.path == '/api/desktop/pair':
                    assert body['code'] == 'fixture-pair-' + identity
                    assert body['kind'] == 'computer'
                    state['pairings'] += 1
                    state['credential'] = 'fixture-%s-%d' % (identity, state['pairings'])
                    self.answer(201, {'token': state['credential'], 'id': identity})
                elif self.path == '/api/desktop/poll':
                    credential = self.headers.get('X-Bridge-Secret')
                    state['seen_credentials'].append(credential)
                    if credential != state['credential']:
                        state['errors'].append('unexpected credential')
                        self.answer(401, {})
                        return
                    assert body['results'] == body['streams'] == []
                    node = body['agent']
                    assert not any(node['capabilities'].values())
                    assert node['share_roots'] == [] and node['route'] == 'direct'
                    if not state['available']:
                        if state['drop']:
                            self.close_connection = True
                        else:
                            self.answer(503, {})
                        return
                    state['nodes'][node['agent_id']] = node
                    state['last_seen'][node['agent_id']] = time.monotonic()
                    state['polls'] += 1
                    from lib.desktop_wire import protocol_version
                    self.answer(200, {'commands': [], 'protocol_version': protocol_version(),
                                      'server_time': time.time()})
                else:
                    self.answer(404, {})

        def do_GET(self):  # noqa: N802
            if self.path == '/api/health':
                with lock:
                    self.answer(200 if state['available'] else 503,
                                {'bootId': 'fixture-' + identity})
                return
            assert self.path == '/api/v4/desktop/nodes'
            assert self.headers['Authorization'] == 'Bearer owner-' + identity
            with lock:
                from lib.desktop import bridge
                now = time.monotonic()
                self.answer(200, {'nodes': [node for node_id, node in state['nodes'].items()
                    if now - state['last_seen'][node_id] < bridge._CONNECTED_WINDOW_S],
                    'service': identity})

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever)
    thread.start()
    base = 'http://127.0.0.1:%d' % server.server_port
    try:
        yield base, state
    finally:
        server.shutdown()
        server.server_close()
        thread.join(5)
        assert not thread.is_alive()


@pytest.mark.parametrize('outage', ['http', 'disconnect'])
def test_one_simulated_installation_keeps_two_service_attachments(tmp_path, monkeypatch, outage):
    import requests
    from desktop import launcher
    from lib.desktop_agent import config
    from lib.desktop_agent._permissions import safe_default
    from lib.desktop_wire import node_protocol
    from tests.support.tofu_node import node_binary as built_node_binary

    binary = str(built_node_binary())
    monkeypatch.setattr(
        node_protocol,
        'node_binary',
        lambda explicit=None: binary if explicit is None else str(explicit),
    )
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(tmp_path / 'desktop.json'))
    monkeypatch.setenv('NO_PROXY', '*')
    monkeypatch.setenv('no_proxy', '*')
    monkeypatch.setattr(launcher, '_log', lambda *args: None)
    node_id = config.node_identity()['node_id']

    def listing(url, identity, expected=True):
        response = requests.get(url + '/api/v4/desktop/nodes', timeout=2,
                                headers={'Authorization': 'Bearer owner-' + identity})
        assert response.status_code == 200
        body = response.json()
        assert body['service'] == identity
        assert [row['agent_id'] for row in body['nodes']] == ([node_id] if expected else [])
        return body['nodes'][0] if expected else None

    with _service('a') as (a, sa), _service('b') as (b, sb):
        state: dict = {}
        runtime = launcher._node_links(state)
        try:
            ra = runtime.join(a + '/#tofu-pair=fixture-pair-a', node_id=node_id)
            rb = runtime.join(b + '/#tofu-pair=fixture-pair-b', node_id=node_id)
            saved = config.attachments()
            runtime.start()
            assert _wait_for(lambda: sa['polls'] and sb['polls'])
            boot = listing(a, 'a')['boot_id']
            assert boot and listing(b, 'b')['boot_id'] == boot
            assert _wait_for(lambda: all(row['last_status'].get('state') == 'ok'
                                         for row in runtime.statuses()))
            assert state['perms'] == safe_default()
            assert len(runtime.statuses()) == 2
            assert runtime.stop()
            assert config.attachments() == saved

            # Restart generates a fresh boot_id while preserving node_id & attachments.
            runtime = launcher._node_links({})
            runtime.start()
            assert _wait_for(lambda: (
                sa['nodes'].get(node_id, {}).get('boot_id') not in (None, boot)
                and sb['nodes'].get(node_id, {}).get('boot_id') not in (None, boot)
            ))
            boot2 = listing(a, 'a')['boot_id']
            assert boot2 != boot and listing(b, 'b')['boot_id'] == boot2
            assert config.node_identity()['node_id'] == node_id
            assert config.attachments() == saved
            assert sa['pairings'] == sb['pairings'] == 1
            assert len(sa['nodes']) == len(sb['nodes']) == 1

            # A service outage changes production status, not B's polling or pairing.
            before_b = sb['polls']
            sa['drop'] = outage == 'disconnect'
            sa['available'] = False
            expected_status = 'unreachable' if sa['drop'] else 'http'
            assert _wait_for(lambda: next(row for row in runtime.statuses()
                if row['id'] == ra['id'])['last_status'].get('state') == expected_status)
            sa['last_seen'][node_id] = 0
            listing(a, 'a', expected=False)
            assert _wait_for(lambda: sb['polls'] > before_b)
            listing(b, 'b')
            assert config.attachments() == saved
            assert sa['pairings'] == sb['pairings'] == 1
            sa['available'] = True
            assert _wait_for(lambda: next(row for row in runtime.statuses()
                if row['id'] == ra['id'])['last_status'].get('state') == 'ok')
            assert listing(a, 'a')['boot_id'] == boot2
            assert config.attachments() == saved

            # Explicit active rejoin renews only A's credential while B stays intact.
            renewed = runtime.join(a + '/#tofu-pair=fixture-pair-a', node_id=node_id)
            assert renewed['id'] == ra['id']
            assert _wait_for(lambda: sa['seen_credentials'][-1] == renewed['secret'])
            assert sa['pairings'] == 2 and sb['pairings'] == 1
            assert next(row for row in config.attachments() if row['id'] == rb['id']) == rb
            assert set(sb['seen_credentials']) == {rb['secret']}
            assert set(sa['seen_credentials']) == {ra['secret'], renewed['secret']}
            assert listing(a, 'a')['agent_id'] == listing(b, 'b')['agent_id'] == node_id

            before_b = sb['polls']
            assert runtime.leave(ra['id'])
            after_a = sa['polls']
            assert _wait_for(lambda: sb['polls'] > before_b)
            assert sa['polls'] == after_a
            assert config.attachments() == [rb]
            assert [row['id'] for row in runtime.statuses()] == [rb['id']]
            sa['last_seen'][node_id] = 0
            listing(a, 'a', expected=False)
            assert listing(b, 'b')['agent_id'] == node_id
            assert sa['errors'] == sb['errors'] == []
        finally:
            assert runtime.stop()
        assert sa['errors'] == sb['errors'] == []


def test_legacy_migration_keeps_another_attachment_and_permission_choices(tmp_path, monkeypatch):
    from lib.desktop_agent import config, host_identity
    from lib.desktop_agent._permissions import safe_default
    from lib.desktop_wire import node_protocol
    from lib.desktop_wire.node_protocol import attachment_id
    from tests.support.tofu_node import node_binary as built_node_binary

    binary = str(built_node_binary())
    monkeypatch.setattr(
        node_protocol,
        'node_binary',
        lambda explicit=None: binary if explicit is None else str(explicit),
    )
    path = tmp_path / 'desktop.json'
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(path))
    monkeypatch.setattr(host_identity, '_SIMULATE_HOST', ('fixture', 'fixture', ''))
    monkeypatch.setattr(host_identity, '_SIMULATE_PLATFORM', 'linux')
    b = {'id': attachment_id('http://127.0.0.1:19002'),
         'url': 'http://127.0.0.1:19002', 'secret': 'fixture-b',
         'candidates': [], 'label': 'B', 'state': 'revoked', 'paired_at': 123}
    choices = {'enabled': False, 'perms': safe_default()}
    roots = [{'name': 'synthetic', 'path': str(tmp_path / 'shared')}]
    path.write_text(json.dumps({'agent_id': 'fixture-node', 'attachments': [b],
        'remote_server': {'url': 'http://127.0.0.1:19001', 'secret': 'fixture-legacy'},
        'share_roots': roots, 'computer_control': choices}))
    rows = config.attachments()
    assert len(rows) == 2
    assert next(row for row in rows if row['id'] == b['id']) == b
    assert next(row for row in rows if row['id'] != b['id'])['secret'] == 'fixture-legacy'
    assert config.attachments() == rows
    persisted = config.load_config()
    assert persisted['remote_server'] == {}
    assert persisted['agent_id'] == 'fixture-node'
    assert persisted['computer_control'] == choices
    assert persisted['share_roots'] == roots
