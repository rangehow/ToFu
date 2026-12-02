"""Node protocol v1: contract, pairing links, migration, multi-node routing,
two-sided permission tiers and revoke.

Authority: contracts/desktop_node_v1.schema.json, lib/desktop_wire/node_protocol.py,
docs/modules/remote_execution.md ("Nodes and pairing", "Permissions").
"""
from __future__ import annotations

pytest_plugins = ('tests._credential_sidecar',)

import json
import threading
from pathlib import Path

import pytest

pytestmark = [pytest.mark.unit, pytest.mark.auth_mode('private')]

ROOT = Path(__file__).resolve().parents[2]
OWNER = 41
OTHER = 42


def _schema():
    return json.loads((ROOT / 'contracts/desktop_node_v1.schema.json').read_text())


def _payload(response):
    body = dict(response.get_json())
    body.pop('ok', None)
    return body


def _validator(definition):
    from jsonschema import Draft202012Validator
    schema = _schema()
    return Draft202012Validator({'$defs': schema['$defs'], '$ref': '#/$defs/' + definition})


# ── Contract ──────────────────────────────────────────────────────────

def test_contract_is_a_valid_schema_with_read_only_default():
    from jsonschema import Draft202012Validator
    schema = _schema()
    Draft202012Validator.check_schema(schema)
    tiers = schema['x-permission-tiers']
    assert tiers['default'] == {tier: tier == 'read' for tier in tiers['order']}
    assert set(tiers['permission_keys']) == set(tiers['order']) - {'read'}


def test_every_device_command_and_desktop_tool_has_a_tier():
    import re
    from lib.desktop_tools import DESKTOP_TOOL_NAMES
    from lib.desktop_wire.node_protocol import required_tier
    rust_mod = (ROOT / 'packages/tofu-node/src/commands/mod.rs').read_text(encoding='utf-8')
    rust_commands: set[str] = set()
    for name in ('SYNC_COMMANDS', 'STREAMED_COMMANDS', 'LINK_COMMANDS'):
        match = re.search(rf'const\s+{name}\s*:\s*&\[&str\]\s*=\s*&\[(.*?)\];', rust_mod, re.S)
        assert match, f'{name} missing from packages/tofu-node/src/commands/mod.rs'
        rust_commands.update(re.findall(r'"([a-z0-9_]+)"', match.group(1)))
    for name in set(_schema()['x-command-tiers']) | rust_commands | set(DESKTOP_TOOL_NAMES):
        assert required_tier(name) is not None, name
    assert required_tier('desktop_system_info', {'type': 'kill'}) == 'exec'
    assert required_tier('desktop_system_info', {'type': 'overview'}) == 'read'
    assert required_tier('not_a_command') is None


def test_device_permission_keys_match_the_contract():
    from lib.desktop_agent._permissions import PERMISSION_KEYS
    assert set(PERMISSION_KEYS) == set(
        _schema()['x-permission-tiers']['permission_keys'].values())


# ── Pairing links ─────────────────────────────────────────────────────

@pytest.mark.parametrize('pasted', [
    'https://h.example/proxy/15000/#tofu-pair=Abc_12-xyz',
    '  https://h.example/proxy/15000#tofu-pair=Abc_12-xyz \n',
    'https://h.example/proxy/15000/#/chat&tofu-pair=Abc_12-xyz',
    'https://h.example/proxy/15000/?tab=1#tofu-pair=Abc_12-xyz',
])
def test_pairing_link_parsing_is_robust(pasted):
    from lib.desktop_wire.node_protocol import parse_pairing_link
    link = parse_pairing_link(pasted)
    assert link.server_url == 'https://h.example/proxy/15000'
    assert link.secret == 'Abc_12-xyz'
    assert link.candidates == ('https://h.example/proxy/15000',)


def test_pairing_link_round_trip_puts_via_routes_first():
    from lib.desktop_wire.node_protocol import build_pairing_link, parse_pairing_link
    text = build_pairing_link('https://h.example/proxy/15000/', 'sec_123',
                              via=['http://10.0.0.5:15000', 'https://h.example/proxy/15000'])
    link = parse_pairing_link(text)
    assert link.candidates == ('http://10.0.0.5:15000', 'https://h.example/proxy/15000')
    _validator('PairingLink').validate({
        'server_url': link.server_url, 'secret': link.secret,
        'candidates': list(link.candidates)})


@pytest.mark.parametrize('bad, code', [
    ('https://h.example/proxy/15000/#/chat', 'not_a_pairing_link'),
    ('https://u:p@h.example/#tofu-pair=abcdef', 'bad_url'),
    ('ftp://h.example/#tofu-pair=abcdef', 'bad_url'),
    ('https://h.example/#tofu-pair=a&tofu-pair=b', 'not_a_pairing_link'),
    ('https://h.example/#tofu-pair=has space', 'bad_secret'),
    ('https://h.example/#tofu-pair=short', 'bad_secret'),
])
def test_bad_pairing_links_are_coded_refusals(bad, code):
    from lib.desktop_wire.node_protocol import PairingInputError, parse_pairing_link
    with pytest.raises(PairingInputError) as exc:
        parse_pairing_link(bad)
    assert exc.value.code == code


# ── Migration of already-paired devices ──────────────────────────────

def test_legacy_remote_server_migrates_once_keeping_credential(tmp_path, monkeypatch):
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(tmp_path / 'agent.json'))
    (tmp_path / 'agent.json').write_text(json.dumps({
        'agent_id': 'abc123',
        'share_roots': [{'name': 'p', 'path': '/tmp/p'}],
        'remote_server': {'url': 'https://tofu.example.com/', 'secret': 'tok_OLD'},
        'attach_candidates': ['http://10.0.0.2:15000'],
    }))
    from lib.desktop_agent.config import attachments, load_config
    rows = attachments()
    assert len(rows) == 1
    assert rows[0]['url'] == 'https://tofu.example.com'
    assert rows[0]['secret'] == 'tok_OLD'
    assert rows[0]['candidates'] == ['http://10.0.0.2:15000']
    assert rows[0]['state'] == 'active'
    _validator('Attachment').validate(rows[0])
    cfg = load_config()
    assert cfg['remote_server'] == {}
    assert cfg['agent_id'] == 'abc123'
    assert cfg['share_roots'] == [{'name': 'p', 'path': '/tmp/p'}]
    assert attachments() == rows  # idempotent


def test_legacy_connect_line_joins_without_network(tmp_path, monkeypatch):
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(tmp_path / 'agent.json'))
    import lib.desktop_agent.attachments as attachments_mod
    from tests.support.tofu_node import node_binary as built_node_binary
    binary = str(built_node_binary())
    record = attachments_mod.join(
        'https://corp.example.com/tofu/\ttok_P', node_id='n1', binary=binary,
    )
    assert (record['url'], record['secret']) == ('https://corp.example.com/tofu', 'tok_P')
    from lib.desktop_agent.config import attachments
    assert attachments() == [record]


def test_join_tries_via_routes_first_and_stops_on_a_refused_code(tmp_path, monkeypatch):
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    import socket
    from urllib.parse import quote
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(tmp_path / 'agent.json'))
    monkeypatch.setenv('NO_PROXY', '*')
    monkeypatch.setenv('no_proxy', '*')
    import lib.desktop_agent.attachments as attachments_mod
    from tests.support.tofu_node import node_binary as built_node_binary
    binary = str(built_node_binary())

    # 1. Closed loopback port as `via` fails fast, then primary route succeeds.
    closed_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    closed_sock.bind(('127.0.0.1', 0))
    dead_port = closed_sock.getsockname()[1]
    closed_sock.close()
    dead_via = f'http://127.0.0.1:{dead_port}'

    seen: list[tuple[str, dict]] = []

    class _OkHandler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):  # noqa: N802
            body = json.loads(self.rfile.read(int(self.headers.get('Content-Length') or 0)) or b'{}')
            seen.append((self.path, body))
            payload = json.dumps({'token': 'tok', 'id': 'cred-1'}).encode()
            self.send_response(201)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    ok_srv = ThreadingHTTPServer(('127.0.0.1', 0), _OkHandler)
    ok_thread = threading.Thread(target=ok_srv.serve_forever, daemon=True)
    ok_thread.start()
    ok_base = f'http://127.0.0.1:{ok_srv.server_port}/p'
    try:
        record = attachments_mod.join(
            f'{ok_base}/#tofu-pair=abcdefgh&via={quote(dead_via, safe="")}',
            node_id='n1', name='box', via_browser=False, binary=binary,
        )
    finally:
        ok_srv.shutdown()
        ok_srv.server_close()

    assert len(seen) == 1
    assert seen[0][0] == '/p/api/desktop/pair'
    assert seen[0][1]['node_id'] == 'n1' and seen[0][1]['code'] == 'abcdefgh' and seen[0][1]['kind'] == 'computer'
    assert record['url'] == ok_base
    assert record['candidates'] == [dead_via]
    from lib.desktop_wire.node_protocol import fingerprint
    assert record['fingerprint'] == fingerprint('n1', 'cred-1')

    # 2. A 409 invalid_code on `via` stops immediately without hitting the second route.
    hits: list[str] = []

    class _RefuseHandler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):  # noqa: N802
            hits.append('via')
            self.send_response(409)
            self.send_header('Content-Length', '2')
            self.end_headers()
            self.wfile.write(b'{}')

    class _NeverHandler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):  # noqa: N802
            hits.append('primary')
            self.send_response(201)
            self.send_header('Content-Length', '2')
            self.end_headers()
            self.wfile.write(b'{}')

    refuse_srv = ThreadingHTTPServer(('127.0.0.1', 0), _RefuseHandler)
    never_srv = ThreadingHTTPServer(('127.0.0.1', 0), _NeverHandler)
    threading.Thread(target=refuse_srv.serve_forever, daemon=True).start()
    threading.Thread(target=never_srv.serve_forever, daemon=True).start()
    try:
        via_url = f'http://127.0.0.1:{refuse_srv.server_port}'
        primary_url = f'http://127.0.0.1:{never_srv.server_port}'
        with pytest.raises(attachments_mod.JoinError) as exc:
            attachments_mod.join(
                f'{primary_url}/#tofu-pair=abcdefgh&via={quote(via_url, safe="")}',
                node_id='n1', via_browser=False, binary=binary,
            )
    finally:
        refuse_srv.shutdown()
        refuse_srv.server_close()
        never_srv.shutdown()
        never_srv.server_close()
    assert exc.value.code == 'invalid_code'
    assert hits == ['via']


def test_sso_fronted_server_is_joined_through_the_signed_in_page(tmp_path, monkeypatch):
    """No direct route answers (an SSO edge returning 401): the Rust node opens
    its loopback relay for the link origin and the page carries the one-shot redeem."""
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    import re
    import requests
    monkeypatch.setenv('TOFU_DESKTOP_CONFIG', str(tmp_path / 'agent.json'))
    monkeypatch.setenv('NO_PROXY', '*')
    monkeypatch.setenv('no_proxy', '*')
    import lib.desktop_agent.attachments as attachments_mod
    from tests.support.tofu_node import node_binary as built_node_binary

    binary = str(built_node_binary())

    class _SsoEdgeHandler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):  # noqa: N802
            _ = self.rfile.read(int(self.headers.get('Content-Length') or 0))
            self.send_response(401)
            self.send_header('Content-Length', '0')
            self.end_headers()

    sso_srv = ThreadingHTTPServer(('127.0.0.1', 0), _SsoEdgeHandler)
    threading.Thread(target=sso_srv.serve_forever, daemon=True).start()
    server_origin = f'http://127.0.0.1:{sso_srv.server_port}'
    server_base = f'{server_origin}/proxy/15000'

    logs: list[str] = []
    out: dict = {}
    worker = threading.Thread(target=lambda: out.update(record=attachments_mod.join(
        f'{server_base}/#tofu-pair=abcdefgh', node_id='n9',
        name='office', log=logs.append, binary=binary, relay_ports=(0, 0))))
    worker.start()

    try:
        def _port() -> int | None:
            for line in list(logs):
                match = re.search(r'relay port (\d+)', line)
                if match:
                    return int(match.group(1))
            return None

        _wait(lambda: _port() is not None)
        base = 'http://127.0.0.1:%d' % _port()
        origin = {'Origin': server_origin}
        assert requests.get(base + '/v1/status', headers={'Origin': 'https://evil.example'},
                            timeout=2).status_code == 403
        assert requests.get(base + '/v1/status', headers=origin, timeout=2).status_code == 200
        job = None
        while job is None:
            taken = requests.get(base + '/v1/take', headers=origin, timeout=15)
            job = taken.json() if taken.status_code == 200 else None
        assert job['url'] == f'{server_base}/api/desktop/pair'
        assert job['payload']['code'] == 'abcdefgh' and job['payload']['node_id'] == 'n9'
        assert requests.post(base + '/v1/result', headers=origin, timeout=2, json={
            'id': job['id'], 'status': 201, 'body': json.dumps({'token': 'tok-via-page'})},
        ).status_code == 200
        worker.join(10)
        assert not worker.is_alive()
        assert out['record']['url'] == server_base
        assert out['record']['secret'] == 'tok-via-page'
        with pytest.raises(requests.RequestException):
            requests.get(base + '/v1/status', headers=origin, timeout=1)
    finally:
        sso_srv.shutdown()
        sso_srv.server_close()


# ── Server: pairing → nodes → routing → tiers → revoke ───────────────

def _bearer(owner):
    from lib.api_keys import create_key
    _row, token = create_key(owner_user_id=owner, name='test-node-%d' % owner,
                             scopes=['chat'])
    return {'Authorization': 'Bearer ' + token}


@pytest.fixture
def clean_bridge():
    from lib.api_keys import list_keys, revoke_key
    from lib.desktop import bridge, node_registry

    def clear():
        with bridge.command_queue_lock:
            bridge.command_queue.clear()
            bridge._agents.clear()
        with node_registry._LOCK:
            node_registry._PRESENCE.clear()
        for owner in (OWNER, OTHER):
            registry = node_registry.NodeRegistry(owner)
            for record in registry.list():
                registry.forget(record['nodeId'])
            for key in list_keys(owner_user_id=owner):
                revoke_key(key['id'], owner_user_id=owner)

    clear()
    yield
    clear()


def _pair(cli, auth, node_id, name, *, confirm=True):
    r = cli.post('/api/v4/desktop/pair-code?base=http://localhost/proxy/15000/',
                 headers=dict(auth, Host='localhost'))
    assert r.status_code == 201, r.get_data(as_text=True)
    body = _payload(r)
    _validator('PairCodeResponse').validate(body)
    from lib.desktop_wire.node_protocol import parse_pairing_link
    link = parse_pairing_link(body['link'])
    assert link.server_url == 'http://localhost/proxy/15000'
    r = cli.post('/api/desktop/pair', json={'code': link.secret, 'node_id': node_id,
                                            'name': name, 'platform': 'linux'})
    assert r.status_code == 201, r.get_data(as_text=True)
    paired = _payload(r)
    _validator('PairResponse').validate(paired)
    assert paired['node_id'] == node_id
    assert paired['node_state'] == 'pending_confirmation'
    from lib.desktop_wire.node_protocol import fingerprint
    assert paired['fingerprint'] == fingerprint(node_id, paired['id'])
    # The 6-digit form of the same pairing is consumed with it.
    assert cli.post('/api/desktop/pair', json={'code': body['code'],
                                               'node_id': node_id}).status_code == 409
    if confirm:
        r = cli.post('/api/v4/desktop/nodes/%s/confirm' % node_id, headers=auth, json={})
        assert r.status_code == 200, r.get_data(as_text=True)
    return paired['token']


def _poll(cli, token, node_id, name, **caps):
    return cli.post('/api/desktop/poll', headers={'X-Bridge-Secret': token}, json={
        'results': [], 'streams': [],
        'agent': {'agent_id': node_id, 'name': name, 'platform': 'linux',
                  'capabilities': caps, 'share_roots': []}})


def test_two_paired_nodes_are_listed_routed_tier_checked_and_revocable(
        flask_client, clean_bridge):
    from lib.desktop import bridge
    auth = _bearer(OWNER)
    status = flask_client.get('/api/v4/desktop/status', headers=auth).get_json()
    assert status['setup_state'] == 'pair'
    assert status['connected'] is False

    tok_a = _pair(flask_client, auth, 'node-a', 'laptop')
    tok_b = _pair(flask_client, auth, 'node-b', 'Workstation')
    # Polls with a results body return without a long-poll wait.
    for token, node, name in ((tok_a, 'node-a', 'laptop'),
                              (tok_b, 'node-b', 'Workstation')):
        bridge.register_agent(node, {'name': name, 'capabilities': {}},
                              user_id=str(OWNER),
                              key_id=_key_id(flask_client, auth, name))
    listing = _payload(flask_client.get('/api/v4/desktop/nodes', headers=auth))
    _validator('NodeListing').validate(listing)
    nodes = {n['node_id']: n for n in listing['nodes']}
    assert set(nodes) == {'node-a', 'node-b'}
    assert all(n['online'] and n['attachment'] == 'paired' for n in nodes.values())
    assert nodes['node-a']['tiers'] == {'read': True, 'write': False, 'exec': False,
                                        'gui': False, 'egress': False,
                                        'codex_login': False}
    status = flask_client.get('/api/v4/desktop/status', headers=auth).get_json()
    assert (status['setup_state'], status['connected']) == ('connected', True)
    # Another owner sees none of them.
    other = flask_client.get('/api/v4/desktop/nodes', headers=_bearer(OTHER)).get_json()
    assert other['nodes'] == []

    # Multi-node routing: unaddressed is refused, addressing by name reaches one.
    _cmd, err = bridge.send_desktop_command('desktop_list_files', {}, timeout=0,
                                            user_id=str(OWNER))
    assert err and 'laptop' in err and 'Workstation' in err
    target, err = bridge.resolve_device_target('workstation', str(OWNER))
    assert err is None and target['agent_id'] == 'node-b'
    delivered = _deliver_and_settle(bridge, 'desktop_list_files', 'node-b')
    assert delivered == ['node-b']

    # Server-side tier admission: read-only node refuses exec before enqueue.
    _cmd, err = bridge.send_desktop_command('desktop_run_command', {'command': 'id'},
                                            timeout=0, target_agent_id='node-b',
                                            user_id=str(OWNER))
    assert err and 'exec permission' in err
    assert not bridge.command_queue
    bridge.register_agent('node-b', {'name': 'Workstation',
                                     'capabilities': {'exec': True}},
                          user_id=str(OWNER), key_id=_key_id(flask_client, auth, 'Workstation'))
    assert _deliver_and_settle(bridge, 'desktop_run_command', 'node-b') == ['node-b']

    # Revoke: the node disappears at once, its pending command fails, its
    # credential no longer polls.
    pending = {}

    def wait_for_result():
        pending['result'] = bridge.send_desktop_command(
            'desktop_list_files', {}, target_agent_id='node-a', user_id=str(OWNER))

    waiter = threading.Thread(target=wait_for_result)
    waiter.start()
    _wait(lambda: bridge.command_queue)
    r = flask_client.delete('/api/v4/desktop/nodes/node-a', headers=auth)
    assert r.status_code == 200, r.get_data(as_text=True)
    assert r.get_json()['disconnected'] == ['node-a']
    waiter.join(5)
    assert pending['result'][1] and 'revoked' in pending['result'][1]
    assert _poll(flask_client, tok_a, 'node-a', 'laptop').status_code == 401
    listing = flask_client.get('/api/v4/desktop/nodes', headers=auth).get_json()
    assert [n['node_id'] for n in listing['nodes']] == ['node-b']
    # Another owner cannot remove this owner's node.
    assert flask_client.delete('/api/v4/desktop/nodes/node-b',
                               headers=_bearer(OTHER)).status_code == 404


def test_token_revoke_disconnects_its_node(flask_client, clean_bridge):
    from lib.desktop import bridge
    auth = _bearer(OWNER)
    _pair(flask_client, auth, 'node-c', 'nas')
    key_id = _key_id(flask_client, auth, 'nas')
    bridge.register_agent('node-c', {'name': 'nas'}, user_id=str(OWNER), key_id=key_id)
    r = flask_client.delete('/api/v4/desktop/token/' + key_id, headers=auth)
    assert r.status_code == 200
    assert r.get_json()['disconnected'] == ['node-c']
    assert not any(a['agent_id'] == 'node-c' for a in bridge.list_agents(str(OWNER)))


def test_offline_paired_node_is_listed_from_the_durable_registry(flask_client, clean_bridge):
    auth = _bearer(OWNER)
    _pair(flask_client, auth, 'node-d', 'old-pc', confirm=False)
    nodes = flask_client.get('/api/v4/desktop/nodes', headers=auth).get_json()['nodes']
    assert [(n['node_id'], n['name'], n['online'], n['state']) for n in nodes] == [
        ('node-d', 'old-pc', False, 'pending')]
    flask_client.post('/api/v4/desktop/nodes/node-d/confirm', headers=auth, json={})
    nodes = flask_client.get('/api/v4/desktop/nodes', headers=auth).get_json()['nodes']
    assert [(n['node_id'], n['online'], n['state']) for n in nodes] == [('node-d', False, 'active')]


def test_legacy_bridge_credential_is_listed_unregistered_until_it_polls(flask_client, clean_bridge):
    from lib.api_keys import create_key
    auth = _bearer(OWNER)
    create_key('old-pc', scopes=['agents:bridge'], owner_user_id=OWNER)
    nodes = flask_client.get('/api/v4/desktop/nodes', headers=auth).get_json()['nodes']
    assert [(n['node_id'], n['name'], n['online'], n['state']) for n in nodes] == [
        (None, 'old-pc', False, 'unregistered')]


def test_pair_link_base_is_pinned_to_the_request_host(flask_client, clean_bridge):
    auth = _bearer(OWNER)
    r = flask_client.post('/api/v4/desktop/pair-code?base=https://evil.example/',
                          headers=dict(auth, Host='localhost'))
    assert r.status_code == 201
    from lib.desktop_wire.node_protocol import parse_pairing_link
    assert 'evil.example' not in parse_pairing_link(r.get_json()['link']).server_url


def test_device_refuses_tiers_it_was_not_granted():
    from lib.desktop_agent._permissions import safe_default
    from lib.desktop_wire.node_protocol import tier_refusal, tiers_from_permissions
    tiers = tiers_from_permissions(safe_default())
    for cmd, params in (('desktop_write_file', {'path': 'x', 'content': ''}),
                        ('desktop_run_command', {'command': 'id'}),
                        ('desktop_screenshot', {}),
                        ('desktop_clipboard', {}),
                        ('egress_http', {}),
                        ('desktop_system_info', {'type': 'kill', 'pid': 1})):
        err = tier_refusal(cmd, params, tiers)
        assert err and 'permission' in err, (cmd, err)


# ── helpers ──────────────────────────────────────────────────────────

def _key_id(cli, auth, name):
    tokens = cli.get('/api/v4/desktop/devices', headers=auth).get_json()['tokens']
    return next(t['id'] for t in tokens if t['name'] == name)


def _wait(predicate):
    import time
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline and not predicate():
        time.sleep(0.01)
    assert predicate()


def _deliver_and_settle(bridge, cmd_type, target):
    """Enqueue to ``target`` by id; return which nodes received it."""
    out = {}

    def call():
        out['result'] = bridge.send_desktop_command(
            cmd_type, {}, timeout=5, target_agent_id=target, user_id=str(OWNER))

    thread = threading.Thread(target=call)
    thread.start()
    _wait(lambda: bridge.command_queue)
    received = []
    for node in ('node-a', 'node-b'):
        cmds = bridge.take_pending_commands(agent_id=node, user_id=str(OWNER))
        for cmd in cmds:
            received.append(node)
            bridge.resolve_results([{'id': cmd['id'], 'result': {'ok': True}}],
                                   agent_id=node, user_id=str(OWNER))
    thread.join(5)
    assert out['result'] == ({'ok': True}, None)
    return received
