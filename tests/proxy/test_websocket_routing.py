"""Routed WebSocket handshakes share the outbound route authority (docs/NETWORK.md)."""
from __future__ import annotations

import ssl

import pytest
from websockets.exceptions import InvalidHandshake

from lib.network_routes import Route
from lib.http_transport.connection_setup import NetworkRoutesExhausted
from lib.http_transport.websocket import connect_routed

pytestmark = pytest.mark.unit

TARGET = 'wss://openws.work.weixin.qq.com/'
ENV = Route('env:g1', 'environment proxy', 'proxy', proxy_url='http://127.0.0.1:17890')
FALLBACK = Route('machine:g2', 'local proxy fallback', 'proxy',
                 proxy_url='http://127.0.0.1:17895')


def _patch_routes(monkeypatch, routes):
    import lib.proxy as proxy

    monkeypatch.setattr(proxy, 'network_route_candidates', lambda *a, **k: list(routes))


def _patch_reports(monkeypatch):
    import lib.proxy as proxy

    reports = []
    monkeypatch.setattr(
        proxy, 'report_network_route',
        lambda url, route, ok, latency=None: reports.append((route.route_id, ok)),
    )
    return reports


class Connection:
    pass


def test_tls_eof_fails_over_to_the_next_route(monkeypatch):
    _patch_routes(monkeypatch, [ENV, FALLBACK])
    reports = _patch_reports(monkeypatch)
    calls = []

    def connect(uri, *, proxy=None, **kwargs):
        calls.append(proxy)
        if proxy == ENV.proxy_url:
            raise ssl.SSLEOFError(8, 'EOF occurred in violation of protocol')
        return Connection()

    connection = connect_routed(TARGET, connect=connect)

    assert isinstance(connection, Connection)
    assert calls == [ENV.proxy_url, FALLBACK.proxy_url]
    assert reports == [(ENV.route_id, False), (FALLBACK.route_id, True)]


def test_direct_route_passes_no_proxy(monkeypatch):
    direct = Route('direct', 'direct', 'direct')
    _patch_routes(monkeypatch, [direct])
    _patch_reports(monkeypatch)
    calls = []

    def connect(uri, *, proxy=None, **kwargs):
        calls.append(proxy)
        return Connection()

    connect_routed(TARGET, connect=connect)

    assert calls == [None]


def test_server_handshake_refusal_is_not_replayed(monkeypatch):
    _patch_routes(monkeypatch, [ENV, FALLBACK])
    _patch_reports(monkeypatch)
    calls = []

    def connect(uri, *, proxy=None, **kwargs):
        calls.append(proxy)
        raise InvalidHandshake('server refused the upgrade')

    repairs = []
    monkeypatch.setattr('lib.http_transport.local_proxy.note_route_exhaustion',
                        lambda uri: repairs.append(uri))
    with pytest.raises(InvalidHandshake):
        connect_routed(TARGET, connect=connect)
    assert calls == [ENV.proxy_url]
    assert repairs == []


def test_explicit_proxy_bypasses_route_selection(monkeypatch):
    import lib.proxy as proxy

    monkeypatch.setattr(proxy, 'network_route_candidates',
                        lambda *a, **k: pytest.fail('must not select a route'))
    calls = []

    def connect(uri, *, proxy=None, **kwargs):
        calls.append(proxy)
        return Connection()

    connect_routed(TARGET, connect=connect, proxy='http://127.0.0.1:9')

    assert calls == ['http://127.0.0.1:9']


def test_route_probe_maps_a_websocket_origin_to_https(monkeypatch):
    from lib.network_routes import probe_route

    captured = {}

    class Response:
        status_code = 200

        def close(self):
            pass

    def request(self, method, url, **kwargs):
        captured['method'] = method
        captured['url'] = url
        return Response()

    monkeypatch.setattr('requests.Session.request', request)

    result = probe_route('wss://example.com/socket', ENV)

    assert captured == {'method': 'HEAD', 'url': 'https://example.com/'}
    assert result.ok


def test_all_routes_failing_raises_the_shared_typed_failure(monkeypatch):
    _patch_routes(monkeypatch, [ENV])
    _patch_reports(monkeypatch)
    repairs = []
    monkeypatch.setattr('lib.http_transport.local_proxy.note_route_exhaustion',
                        lambda uri: repairs.append(uri))

    def connect(uri, *, proxy=None, **kwargs):
        raise ConnectionRefusedError('no listener')

    with pytest.raises(NetworkRoutesExhausted):
        connect_routed(TARGET, connect=connect)
    assert repairs == [TARGET]
