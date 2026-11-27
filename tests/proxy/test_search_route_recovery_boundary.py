"""Search's host transport and shared route health have distinct failure owners.

All traffic is confined to one test-owned loopback server. Synthetic origin DNS
is resolved there, so the real configured direct and proxy routes are exercised
without reading the host's routing configuration or reaching external services.
"""
from __future__ import annotations

import json
import socket
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler
from types import SimpleNamespace
from urllib.parse import urlsplit

import pytest
import requests

from lib import network_routes, proxy
from lib.http_transport.connection_setup import NetworkRoutesExhausted
from lib.network_routes import RouteManager
from lib.search.network_transport import requests_transport
from tests.proxy.test_unified_network import isolated_routes  # noqa: F401
from tests.support.loopback import LoopbackThreadingHTTPServer

pytestmark = pytest.mark.unit


@pytest.fixture
def synthetic_network(monkeypatch, isolated_routes):  # noqa: F811
    """A proxy and two origins on a single isolated, test-owned socket."""
    state = SimpleNamespace(
        guard=threading.Condition(),
        requests=[],
        reject_probe=False,
        reject_engine=False,
        hold_probes=False,
        release=threading.Event(),
        active_alpha=0,
        max_active_alpha=0,
        clock=[100.0],
    )

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def _answer(self):
            host = (urlsplit(self.path).hostname or
                    self.headers['Host'].split(':', 1)[0]).lower()
            tracked = self.command == 'HEAD' and host == 'alpha.invalid'
            with state.guard:
                state.requests.append((self.command, host))
                if tracked:
                    state.active_alpha += 1
                    state.max_active_alpha = max(
                        state.max_active_alpha, state.active_alpha)
                hold = tracked and state.hold_probes
                reject_probe = state.reject_probe
                reject_engine = state.reject_engine
                state.guard.notify_all()
            try:
                if hold and not state.release.wait(10):
                    return
            finally:
                if tracked:
                    with state.guard:
                        state.active_alpha -= 1
            if self.command == 'HEAD' and host == 'alpha.invalid' and reject_probe:
                status, body = 407, b''
            elif self.command == 'GET' and host == 'alpha.invalid' and reject_engine:
                status, body = 403, b''
            else:
                status = 200
                body = json.dumps([
                    {'url': 'http://content.invalid/guide', 'title': 'Quasar latency guide',
                     'snippet': 'Quasar latency measurements', 'source': host},
                    {'url': 'http://blocked.invalid/private', 'title': 'Quasar latency restricted',
                     'snippet': 'Quasar latency restricted source', 'source': host},
                ]).encode()
            self.send_response(status)
            self.send_header('content-type', 'application/json')
            self.send_header('content-length', str(len(body) if self.command == 'GET' else 0))
            self.end_headers()
            if self.command == 'GET' and body:
                self.wfile.write(body)

        do_HEAD = _answer
        do_GET = _answer

    server = LoopbackThreadingHTTPServer(('127.0.0.1', 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    address = f'http://127.0.0.1:{server.server_port}'
    state.alpha = f'http://alpha.invalid:{server.server_port}/search'
    state.beta = f'http://beta.invalid:{server.server_port}/search'
    real_getaddrinfo = socket.getaddrinfo

    def local_dns(host, *args, **kwargs):
        if host in ('alpha.invalid', 'beta.invalid'):
            host = '127.0.0.1'
        if host != '127.0.0.1':
            raise AssertionError('synthetic network attempted unexpected DNS')
        return real_getaddrinfo(host, *args, **kwargs)

    monkeypatch.setattr(socket, 'getaddrinfo', local_dns)
    isolated_routes._proxy_pool = [
        {'id': 'test', 'name': 'test', 'scope': 'global', 'enabled': True, 'url': address}]
    manager = RouteManager(clock=lambda: state.clock[0], jitter=lambda value: value)
    monkeypatch.setattr(network_routes, 'manager', manager)
    state.manager = manager
    try:
        yield state
    finally:
        state.release.set()
        manager.close()
        server.shutdown()
        server.server_close()
        thread.join()


def test_route_auth_failure_is_origin_scoped_and_half_open_probes_are_shared(synthetic_network):
    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.network_transport import NetworkSession

    state = synthetic_network
    state.reject_probe = True
    alpha_routes = proxy.network_route_specs(state.alpha)
    beta_routes = proxy.network_route_specs(state.beta)
    assert {route.mode for route in alpha_routes} == {'direct', 'proxy'}
    assert proxy.network_route_candidates(state.alpha) == []
    assert state.manager.verdict(state.alpha, alpha_routes) == 'geo_blocked'
    assert state.manager.recovery_delay(state.alpha, alpha_routes) is None
    assert proxy.network_route_candidates(state.beta)
    assert state.manager.verdict(state.beta, beta_routes) == 'ok'

    cfg = SearchConfig(requests_transport=requests_transport)
    with bind_call_config(cfg), NetworkSession() as session:
        # The search adapter uses the real route admission and raises a typed
        # refusal for the blocked origin, not an empty successful response.
        with pytest.raises(NetworkRoutesExhausted):
            session.get(state.alpha, timeout=2)
        assert session.get(state.beta, timeout=2).status_code == 200

        with state.guard:
            assert state.requests.count(('HEAD', 'alpha.invalid')) == 2
            state.reject_probe = False
            state.hold_probes = True
        state.clock[0] += max(state.manager.circuit_delay(state.alpha, r)
                              for r in alpha_routes) + 1
        barrier = threading.Barrier(9)

        def candidates():
            barrier.wait()
            return proxy.network_route_candidates(state.alpha)

        try:
            with ThreadPoolExecutor(max_workers=8) as executor:
                futures = [executor.submit(candidates) for _ in range(8)]
                barrier.wait()
                with state.guard:
                    assert state.guard.wait_for(
                        lambda: state.requests.count(('HEAD', 'alpha.invalid')) == 4, timeout=10)
                state.release.set()
                assert all(future.result() for future in futures)
                # Let the second concurrent probe settle before the next real
                # request, so the count below measures this wave only.
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    status = state.manager.status()['routes'].get(
                        f'http://{urlsplit(state.alpha).netloc}')
                    if status and all(
                            status.get(route.route_id, {}).get('healthy')
                            for route in alpha_routes):
                        break
                    time.sleep(0.01)
                else:
                    pytest.fail('half-open probes did not settle')
        finally:
            state.release.set()
        assert session.get(state.alpha, timeout=2).status_code == 200
    with state.guard:
        # Eight concurrent callers share one probe per concrete route; a
        # sequential extra probe after completion is not a thundering herd.
        assert state.max_active_alpha <= len(alpha_routes)
        assert state.requests.count(('HEAD', 'alpha.invalid')) <= 6
    assert state.manager.verdict(state.alpha, alpha_routes) == 'ok'
    assert state.manager.verdict(state.beta, beta_routes) == 'ok'


def test_engine_failures_do_not_poison_shared_routes_or_partial_results(monkeypatch, synthetic_network):
    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.fetch import fetch_page_content
    from tofu_search.search import _common, orchestrator

    state = synthetic_network
    state.reject_engine = True
    clock = [1_000.0]
    monkeypatch.setattr(_common, 'time', SimpleNamespace(
        time=lambda: clock[0], monotonic=time.monotonic, sleep=time.sleep))
    circuit = _common._EngineCircuit()
    monkeypatch.setattr(_common, 'engine_circuit', circuit)
    cfg = SearchConfig(requests_transport=requests_transport, min_request_interval_ms=0,
                       skip_domains={'blocked.invalid'})

    def engine(name, url):
        def search(query, n=6, freshness=''):
            return _common.http_search_get(
                name=name, url=url, params={}, query=query, parser=lambda response: response.json(),
                max_results=n, timeout=2)
        return search

    alpha = engine('Bing', state.alpha)
    beta = engine('Brave', state.beta)
    monkeypatch.setattr(orchestrator, 'search_bing', alpha)
    monkeypatch.setattr(orchestrator, 'search_brave', beta)

    with bind_call_config(cfg):
        for _ in range(circuit.FAIL_THRESHOLD):
            with pytest.raises(requests.HTTPError, match='HTTP 403'):
                alpha('Quasar latency')
    assert circuit.is_open('Bing') and not circuit.is_open('Brave')
    assert state.manager.verdict(state.alpha, proxy.network_route_specs(state.alpha)) == 'ok'

    result = orchestrator.perform_web_search(
        'Quasar latency', engines=['Bing', 'Brave'], fetch_pages=False,
        filter_pages=False, rerank=False, config=cfg)
    assert [row['url'] for row in result] == ['http://content.invalid/guide']
    assert result._search_diag['engine_unavailable']['Bing'] == 'circuit_open'
    assert 'Brave' in result._search_diag['engine_ok']
    with bind_call_config(cfg):
        diag = {}
        assert not fetch_page_content('http://blocked.invalid/private', diag=diag)
        assert diag.get('reason') == 'skip_domain'
    assert all('blocked.invalid' not in key for key in state.manager.status()['routes'])

    # A failed half-open engine probe opens that engine again; a subsequent
    # successful probe closes it. The other origin remains independently usable.
    clock[0] += circuit.COOLDOWN + 1
    assert not circuit.is_open('Bing')
    with bind_call_config(cfg), pytest.raises(requests.HTTPError, match='HTTP 403'):
        alpha('Quasar latency')
    assert circuit.is_open('Bing') and not circuit.is_open('Brave')
    assert state.manager.verdict(state.beta, proxy.network_route_specs(state.beta)) == 'ok'
    clock[0] += circuit.COOLDOWN + 1
    state.reject_engine = False
    with bind_call_config(cfg):
        assert alpha('Quasar latency')
    assert not circuit.is_open('Bing') and not circuit.last_call_failed('Bing')
    assert state.manager.verdict(state.alpha, proxy.network_route_specs(state.alpha)) == 'ok'
