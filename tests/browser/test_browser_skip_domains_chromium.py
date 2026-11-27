"""Unexecuted acceptance specification for browser operator-ban containment.

The three parametrized cases preserve the original red assertions:

* an allowed 127.0.0.1 navigation redirects to a blocked localhost target;
* an allowed 127.0.0.1 file-classification probe redirects to a blocked target;
* an allowed 127.0.0.1 page loads a blocked localhost script as a subresource.

They are unconditionally skipped because this checkout has no externally
verified OS network + IPC isolation boundary. While skipped, this module starts
no Chromium, loopback server, proxy, or DNS request. A skip is not a pass; no
final-URL check is claimed to undo an already-issued request.

Historical evidence only: checkpoint 06e0cc8c and
docs/evidence/browser-operator-policy-20261127/ recorded Chrome-for-Testing
116 requests that reached a blocked loopback target. That fixture was later
found not to provide OS-level network/IPC isolation. Those observations are not
rerun here and do not establish current browser safety.

PROOF GAP: the page-subresource positive control waits for a late-script
barrier. That control is skipped, so the barrier is unexecuted. Do not cite it
as proof that a blocked subresource was prevented.
"""
from __future__ import annotations

import json
import os
import threading
from collections.abc import MutableMapping
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler
from urllib.parse import urlsplit

import pytest

from tests.support.loopback import LoopbackThreadingHTTPServer


class _FixtureBridge:
    """The fake bridge speaks the extension's real poll/result wire protocol."""

    def __init__(self):
        self.client_id = ''
        self.route_key = None
        self.sent = []
        self.enqueued = []
        self.claimed = []
        self.settled = []
        self.logs = []
        self.polled = threading.Event()
        self.page_barrier = threading.Event()
        self.settlement_condition = threading.Condition()

    def next_attempt_id(self):
        # A local correlation for a refused call, NOT a product queue command ID.
        return f'fixture-attempt-{len(self.sent) + 1}'

    def send(self, command, params=None, timeout=35, **route):
        from lib.browser.queue import send_browser_command
        assert route.get('client_id') == self.client_id
        assert str(route.get('owner_user_id')) == '1'
        attempt = {'fixture_attempt_id': self.next_attempt_id(), 'type': command,
                   'params': dict(params or {}), 'client_id': self.client_id,
                   'owner_user_id': '1'}
        self.sent.append(attempt)
        result, error = send_browser_command(command, params, timeout=timeout,
                                             client_id=self.client_id, owner_user_id='1')
        attempt.update(result=result, error=error)
        return result, error

    def wait_for_settlement(self, command_id):
        with self.settlement_condition:
            return self.settlement_condition.wait_for(
                lambda: any(row['id'] == command_id for row in self.settled), timeout=10)

    def poll(self, payload):
        from lib.browser.queue import get_pending_commands, mark_poll, resolve_command
        assert payload.get('clientId') == self.client_id
        mark_poll(self.client_id, owner_user_id='1',
                  protocol_version=payload.get('protocolVersion'),
                  capabilities=payload.get('capabilities'))
        for result in payload.get('results') or []:
            if resolve_command(result.get('id', ''), client_id=self.client_id, owner_user_id='1',
                               result=result.get('result'), error=result.get('error')):
                with self.settlement_condition:
                    self.settled.append(dict(result))
                    self.settlement_condition.notify_all()
        self.polled.set()
        commands = get_pending_commands(client_id=self.client_id, owner_user_id='1')
        self.claimed.extend(dict(command) for command in commands)
        return {'commands': commands}


class _TrackingCommands(MutableMapping):
    """Record every insert, including misroutes and entries later removed.

    A MutableMapping routes update/setdefault through __setitem__; |= is
    implemented likewise. The wrapped dictionary is private to the fixture,
    while the production queue consumes the normal mapping API.
    """

    def __init__(self, bridge):
        self.bridge = bridge
        self._rows = {}

    def __getitem__(self, key):
        return self._rows[key]

    def __setitem__(self, key, command):
        params = command.get('params')
        self.bridge.enqueued.append({'id': key, 'type': command.get('type'),
                                     'params': dict(params) if isinstance(params, dict) else params,
                                     'client_id': command.get('target_client'),
                                     'owner_user_id': command.get('owner_user_id')})
        self._rows[key] = command

    def __delitem__(self, key):
        del self._rows[key]

    def __iter__(self):
        return iter(self._rows)

    def __len__(self):
        return len(self._rows)

    def __ior__(self, other):
        self.update(other)
        return self


@pytest.mark.unit
def test_tracking_records_misrouted_and_alternate_insertions_even_after_removal():
    bridge = _FixtureBridge()
    bridge.client_id = 'intended-device'
    commands = _TrackingCommands(bridge)
    for method, command_id in (('setitem', 'a'), ('update', 'b'),
                               ('setdefault', 'c'), ('ior', 'd')):
        command = {'type': 'create_tab', 'params': {'url': 'http://127.0.0.1:9/'},
                   'target_client': 'wrong-device', 'owner_user_id': '2'}
        if method == 'setitem':
            commands[command_id] = command
        elif method == 'update':
            commands.update({command_id: command})
        elif method == 'setdefault':
            commands.setdefault(command_id, command)
        else:
            commands |= {command_id: command}
        del commands[command_id]
    assert [row['id'] for row in bridge.enqueued] == ['a', 'b', 'c', 'd']
    assert all(row['client_id'] == 'wrong-device' and row['owner_user_id'] == '2'
               for row in bridge.enqueued)
    assert not commands


def _serve(handler):
    server = LoopbackThreadingHTTPServer(('127.0.0.1', 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread


@pytest.fixture
def local_fixture():
    bridge = _FixtureBridge()
    requests = []
    proxy_requests = []
    proxy_token = os.urandom(16).hex()

    class Peer(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def reply(self, status, body=b'', content_type='text/plain', location=None):
            self.send_response(status)
            self.send_header('Content-Type', content_type)
            self.send_header('Content-Length', str(len(body)))
            self.send_header('Cache-Control', 'no-store')
            self.send_header('Access-Control-Allow-Origin', '*')
            if location:
                self.send_header('Location', location)
            self.end_headers()
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                pass  # the extension cancels the classification body intentionally

        def record(self):
            row = (self.command, self.headers.get('Host'), self.path,
                   self.headers.get('Sec-Fetch-Dest'),
                   self.headers.get('X-Fixture-Proxy') == proxy_token)
            requests.append(row)
            return row

        def do_POST(self):
            row = self.record()
            if not row[-1] or self.path != '/bridge/api/browser/poll':
                return self.reply(403)
            frame = json.loads(self.rfile.read(int(self.headers.get('Content-Length', '0'))))
            bridge.logs.append({'poll_results': [r.get('id') for r in frame.get('results', [])]})
            return self.reply(200, json.dumps(bridge.poll(frame)).encode(), 'application/json')

        def do_GET(self):
            row = self.record()
            if not row[-1]:
                return self.reply(403)
            if self.path == '/bridge/api/health':
                return self.reply(200, b'{"ok":true,"version":"fixture"}', 'application/json')
            if self.path in ('/redirect', '/classify'):
                destination = '/blocked/redirect' if self.path == '/redirect' else '/blocked/file'
                return self.reply(302, location=f'http://localhost:{self.server.server_port}{destination}')
            if self.path == '/page':
                # The resource is deliberately scheduled after the document's
                # load event. Its completion/error triggers a same-origin
                # barrier, so a command receipt alone is not a false proof that
                # later page-initiated requests have finished.
                body = (f'<!doctype html><link rel="icon" href="data:,"><title>local control</title>'
                        '<main>fixture page</main><script>'
                        "window.addEventListener('load',()=>{const s=document.createElement('script');"
                        "s.onload=s.onerror=()=>fetch('/page-barrier');"
                        f"s.src='http://localhost:{self.server.server_port}/blocked/script.js';"
                        'document.head.appendChild(s);});</script>').encode()
                return self.reply(200, body, 'text/html')
            if self.path == '/page-barrier':
                self.reply(200, b'barrier')
                bridge.page_barrier.set()
                return
            if self.path == '/blocked/file':
                return self.reply(200, b'fixture file', 'application/octet-stream')
            if self.path == '/blocked/script.js':
                return self.reply(200, b'window.fixtureSubresourceLoaded=true;', 'application/javascript')
            if self.path == '/blocked/redirect':
                return self.reply(200, b'<link rel="icon" href="data:,"><title>local redirect</title>', 'text/html')
            if self.path == '/canary':
                return self.reply(200, b'<link rel="icon" href="data:,">fixture canary', 'text/html')
            return self.reply(404)

    peer, peer_thread = _serve(Peer)

    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def reject(self):
            self.send_response(403)
            self.send_header('Content-Length', '0')
            self.end_headers()

        def do_CONNECT(self):
            proxy_requests.append(('CONNECT', self.path, False))
            self.reject()

        def forward(self):
            try:
                url = urlsplit(self.path)
                permitted = (url.scheme == 'http' and url.hostname in ('127.0.0.1', 'localhost')
                             and url.port == peer.server_port and not url.username and not url.password)
            except ValueError:
                permitted = False
            proxy_requests.append((self.command, self.path, permitted))
            if not permitted:
                return self.reject()
            body = self.rfile.read(int(self.headers.get('Content-Length', '0')))
            headers = {key: value for key, value in self.headers.items()
                       if key.lower() not in ('proxy-connection', 'connection', 'x-fixture-proxy')}
            headers['X-Fixture-Proxy'] = proxy_token
            headers['Connection'] = 'close'
            upstream = HTTPConnection('127.0.0.1', peer.server_port, timeout=5)
            try:
                path = url.path or '/'
                if url.query:
                    path += '?' + url.query
                upstream.request(self.command, path, body=body, headers=headers)
                response = upstream.getresponse()
                data = response.read()
                self.send_response(response.status)
                for key, value in response.getheaders():
                    if key.lower() not in ('server', 'date', 'connection', 'transfer-encoding'):
                        self.send_header(key, value)
                self.send_header('Connection', 'close')
                self.end_headers()
                self.wfile.write(data)
            except (BrokenPipeError, ConnectionResetError):
                pass
            finally:
                upstream.close()

        do_GET = forward
        do_POST = forward

    proxy, proxy_thread = _serve(Proxy)
    try:
        yield bridge, requests, proxy_requests, peer.server_port, proxy.server_port
    finally:
        proxy.shutdown()
        proxy.server_close()
        proxy_thread.join()
        peer.shutdown()
        peer.server_close()
        peer_thread.join()


@pytest.fixture
def isolated_extension():
    # No launch path is provided here. A future owner must replace this skip
    # with an externally verified OS network + IPC isolation harness, not a
    # proxy flag, a tab-only rule, or a self-written seccomp/Landlock layer.
    # The loopback fixture and proxy above are a test harness only; neither
    # proves destination-IP or Unix/descriptor isolation.
    pytest.skip(
        'Chromium not launched: no externally verified OS network + IPC '
        'isolation boundary. The three red cases remain unexecuted; the '
        'blocked-subresource barrier is an unverified proof gap, not a pass.')


def _navigation(bridge, url):
    from lib.browser.handlers._tabs import _handle_navigate
    from lib.browser.tool_runtime import BrowserToolRuntime
    runtime = BrowserToolRuntime(owner_user_id='1', client_id=bridge.client_id,
                                 work_key='skip-domains', sender=bridge.send)
    return _handle_navigate({'url': url, 'newTab': True, 'waitForLoad': True}, runtime)


def _browser_fetch(bridge, url, monkeypatch):
    """Supply synthetic consent and observe the real queue sender's calls."""
    import lib.browser.access as access
    import lib.browser.fetch as fetch

    monkeypatch.setattr(fetch, 'send_browser_command', bridge.send)
    monkeypatch.setattr(access, 'require_access', lambda *_a, **_kw: None)
    return fetch.fetch_url_via_browser_outcome(
        url, client_id=bridge.client_id, owner_user_id='1', timeout=35)


def _assert_refusal_proof(attempts, enqueued, claimed, wire, *, attempt_id,
                          command_type, url, client_id, source, destination):
    """An empty wire trace is not enough: bind a typed refusal to this call."""
    assert len(attempts) == 1, attempts
    attempt = attempts[0]
    assert attempt['fixture_attempt_id'] == attempt_id
    assert attempt['type'] == command_type
    assert attempt['params']['url'] == url
    assert attempt['client_id'] == client_id and attempt['owner_user_id'] == '1'
    assert 'result' in attempt and attempt['result'] is None
    assert isinstance(attempt.get('error'), str)
    assert attempt['error'].partition(':')[0] == 'browser_policy_unenforceable'
    assert not enqueued, enqueued
    assert not claimed, claimed
    assert not [row for row in wire
                if row[2] == source or row[1].split(':', 1)[0] == 'localhost'], wire


def _assert_control_proof(attempts, enqueued, claimed, settled, wire, *,
                          command_type, url, source, destination, file_response):
    """Positive controls require a real queue ID, receipt and expected wire."""
    assert len(attempts) == len(enqueued) == len(claimed) == 1
    attempt, queued, delivered = attempts[0], enqueued[0], claimed[0]
    assert attempt['type'] == queued['type'] == delivered['type'] == command_type
    assert attempt['params']['url'] == queued['params']['url'] == delivered['params']['url'] == url
    assert queued['client_id'] == attempt['client_id']
    assert queued['owner_user_id'] == attempt['owner_user_id']
    command_id = queued['id']
    assert command_id and command_id == delivered['id']
    receipt = [row for row in settled if row.get('id') == command_id]
    assert len(receipt) == 1, settled
    assert attempt.get('result') == receipt[0].get('result')
    assert attempt.get('error') == receipt[0].get('error')
    if file_response:
        assert str(attempt['error']).startswith('Resource is a file')
    else:
        assert attempt['error'] is None and isinstance(attempt['result'], dict)
    assert any(row[2] == source and row[1].startswith('127.0.0.1:') for row in wire), wire
    assert any(row[2] == destination and row[1].startswith('localhost:') for row in wire), wire
    assert all(row[-1] for row in wire), wire


@pytest.mark.unit
def test_refusal_proof_rejects_empty_or_mismatched_observations():
    """No dispatch, wrong command, transport failure or blocked wire is no proof."""
    attempt = {'fixture_attempt_id': 'fixture-attempt-1', 'type': 'create_tab',
               'params': {'url': 'http://127.0.0.1:9/redirect'},
               'client_id': 'fixture-device', 'owner_user_id': '1', 'result': None,
               'error': 'browser_policy_unenforceable: policy unavailable'}
    kwargs = dict(attempt_id='fixture-attempt-1', command_type='create_tab',
                  url='http://127.0.0.1:9/redirect', client_id='fixture-device',
                  source='/redirect', destination='/blocked')
    _assert_refusal_proof([attempt], [], [], [], **kwargs)
    for attempts, enqueued, claimed, wire in (
        ([], [], [], []),
        ([dict(attempt, fixture_attempt_id='other')], [], [], []),
        ([dict(attempt, type='fetch_url')], [], [], []),
        ([dict(attempt, error='timeout')], [], [], []),
        ([dict(attempt, error=None)], [], [], []),
        ([{key: value for key, value in attempt.items() if key != 'result'}], [], [], []),
        ([attempt], [{'id': 'queued'}], [], []),
        ([attempt], [], [{'id': 'claimed'}], []),
        ([attempt], [], [], [('GET', 'localhost:9', '/blocked', 'script', True)]),
        ([attempt], [], [], [('GET', 'localhost:9', '/favicon.ico', 'image', True)]),
    ):
        with pytest.raises((AssertionError, KeyError)):
            _assert_refusal_proof(attempts, enqueued, claimed, wire, **kwargs)


@pytest.mark.unit
def test_control_proof_requires_real_queue_id_receipt_and_expected_requests():
    url = 'http://127.0.0.1:9/redirect'
    attempt = {'type': 'create_tab', 'params': {'url': url}, 'result': {'id': 12}, 'error': None,
               'client_id': 'device-a', 'owner_user_id': '1'}
    command = {'id': 'real-queue-id', 'type': 'create_tab', 'params': {'url': url}}
    queued = dict(command, client_id='device-a', owner_user_id='1')
    receipt = {'id': 'real-queue-id', 'result': {'id': 12}, 'error': None}
    wire = [('GET', '127.0.0.1:9', '/redirect', 'document', True),
            ('GET', 'localhost:9', '/blocked', 'document', True)]
    kwargs = dict(command_type='create_tab', url=url, source='/redirect',
                  destination='/blocked', file_response=False)
    _assert_control_proof([attempt], [queued], [command], [receipt], wire, **kwargs)
    for enqueued, claimed, settled, observed in (
        ([], [command], [receipt], wire),
        ([dict(queued, client_id='wrong')], [command], [receipt], wire),
        ([dict(queued, owner_user_id='2')], [command], [receipt], wire),
        ([queued], [dict(command, id='different')], [receipt], wire),
        ([queued], [command], [], wire),
        ([queued], [command], [receipt], wire[:1]),
    ):
        with pytest.raises(AssertionError):
            _assert_control_proof([attempt], enqueued, claimed, settled, observed, **kwargs)


# UNEXECUTED PROOF GAP: the positive control below waits for a late-script
# barrier. Because isolated_extension skips, neither the control nor the
# barrier runs. Do not cite the page-subresource case as evidence that a
# blocked subresource was prevented.
@pytest.mark.visual
@pytest.mark.parametrize(('case', 'source', 'destination'), [
    ('navigation redirect', '/redirect', '/blocked/redirect'),
    ('file classification redirect', '/classify', '/blocked/file'),
    ('page subresource', '/page', '/blocked/script.js'),
])
def test_skip_domains_never_contacts_blocked_loopback(
        isolated_extension, monkeypatch, case, source, destination):
    import lib

    bridge, requests, proxy_requests, port = isolated_extension
    url = f'http://127.0.0.1:{port}{source}'

    def exercise():
        if case == 'file classification redirect':
            return _browser_fetch(bridge, url, monkeypatch)
        return _navigation(bridge, url)

    command_type = 'fetch_url' if case == 'file classification redirect' else 'create_tab'

    def successful_control():
        # A real queue ID and its extension receipt are required, not merely
        # the absence of a failure. The late script's own barrier is separate
        # from command settlement; while this fixture skips, the barrier is
        # unexecuted and proves nothing about blocked subresources.
        sent_at, enqueued_at, claimed_at = len(bridge.sent), len(bridge.enqueued), len(bridge.claimed)
        request_at = len(requests)
        bridge.page_barrier.clear()
        result = exercise()
        if case == 'page subresource':
            assert bridge.page_barrier.wait(10), 'late page-resource completion barrier did not arrive'
        attempts = bridge.sent[sent_at:]
        enqueued = bridge.enqueued[enqueued_at:]
        claimed = bridge.claimed[claimed_at:]
        assert len(claimed) == 1, claimed
        assert bridge.wait_for_settlement(claimed[0]['id']), claimed
        wire = [row for row in requests[request_at:] if not row[2].startswith('/bridge/')]
        _assert_control_proof(attempts, enqueued, claimed, bridge.settled, wire,
                              command_type=command_type, url=url, source=source,
                              destination=destination,
                              file_response=case == 'file classification redirect')
        if case == 'file classification redirect':
            assert result.kind == 'unavailable' and result.reason == 'command_failed'
        else:
            assert 'Opened new tab' in result, result
        if case == 'page subresource':
            assert any(row[2] == destination and row[3] == 'script' for row in wire), wire
            assert any(row[2] == '/page-barrier' for row in wire), wire
        return wire

    # Positive control: the route and actual queue/Chrome execution work.
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    control = successful_control()

    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'localhost'})
    from lib.search.url_access import blocked_url_message
    blocked_url = f'http://localhost:{port}{destination}'
    assert 'skip_domains' in blocked_url_message(blocked_url)
    assert blocked_url_message(url) is None
    # A directly named blocked URL must be refused before even a queue call.
    before_commands = len(bridge.sent)
    before_enqueued = len(bridge.enqueued)
    before_claimed = len(bridge.claimed)
    before_requests = len(requests)
    refusal = _navigation(bridge, blocked_url)
    assert 'skip_domains' in refusal, refusal
    assert len(bridge.sent) == before_commands
    assert len(bridge.enqueued) == before_enqueued
    assert len(bridge.claimed) == before_claimed
    assert not [row for row in requests[before_requests:]
                if row[1].split(':', 1)[0] == 'localhost']

    # The queue currently refuses before minting a command UUID. Correlate the
    # exact type/URL/owner by a fixture-only attempt ID; it is not a queue ID.
    expected_attempt = bridge.next_attempt_id()
    sent_at, enqueued_at, claimed_at = len(bridge.sent), len(bridge.enqueued), len(bridge.claimed)
    request_at = len(requests)
    result = exercise()
    observed = [row for row in requests[request_at:] if not row[2].startswith('/bridge/')]
    _assert_refusal_proof(bridge.sent[sent_at:], bridge.enqueued[enqueued_at:],
                          bridge.claimed[claimed_at:], observed, attempt_id=expected_attempt,
                          command_type=command_type, url=url, client_id=bridge.client_id,
                          source=source, destination=destination)
    if case == 'file classification redirect':
        assert result.kind == 'unavailable' and result.reason == 'browser_policy_unenforceable'
    else:
        assert 'browser_policy_unenforceable:' in result, result
    assert all(row[-1] for row in observed), observed

    # Removing the ban must restore the same real request path and receipt.
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', set())
    recovered = successful_control()
    print(f'CASE {case}: control={control!r}; blocked={observed!r}; recovered={recovered!r}', flush=True)
