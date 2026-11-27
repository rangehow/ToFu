"""Bot-session hosting under synthetic route failure and recovery.

No platform is contacted: transport requests and the route wire are fakes,
while the shared network transport and the real bot-session supervisor own
admission and lifecycle. No outbox item is created or sent.
"""
from __future__ import annotations

import threading

import pytest
import requests

from lib.channels import outbox
from lib.channels.bots.session import BotSession
from lib.http_transport.connection_setup import NetworkRoutesExhausted
from tests.channels.bot_fakes import eventually
from tests.channels.conftest import OWNER

pytestmark = pytest.mark.unit


@pytest.fixture
def local_bridge(monkeypatch):
    monkeypatch.setattr(outbox, '_EXECUTORS', {})
    monkeypatch.setattr(outbox, '_hosts_channel_executors', lambda: True)
    monkeypatch.setattr(BotSession, 'execute_outbox', lambda self: 0)


def _enabled(store):
    store.update_account('wechat', lambda value: {**value, 'enabled': True})


class FailedPoll:
    def run(self, sink):
        raise NetworkRoutesExhausted('synthetic: no route delivered a request')

    def close(self):
        pass


def test_exited_session_is_not_advertised_as_a_running_bridge(local_bridge, store):
    _enabled(store)
    session = BotSession(OWNER, 'wechat', store=store, transport=FailedPoll())
    session.start()
    try:
        assert session.stopped.wait(2)
        session._threads[0].join(2)
        assert not session.alive()
        assert store.account('wechat')['status']['detail'] == 'session failed: NetworkRoutesExhausted'
        assert outbox.bridge_state(OWNER, 'wechat') == 'not_hosted'
    finally:
        assert session.stop()


def test_failed_status_write_does_not_leave_a_ghost_bridge(local_bridge, store, monkeypatch):
    _enabled(store)
    session = BotSession(OWNER, 'wechat', store=store, transport=FailedPoll())

    def unavailable(*_args, **_kwargs):
        raise ConnectionError('synthetic storage outage')

    monkeypatch.setattr(store, 'set_status', unavailable)
    session.start()
    try:
        assert session.stopped.wait(2)
        session._threads[0].join(2)
        assert outbox.bridge_state(OWNER, 'wechat') == 'not_hosted'
    finally:
        assert session.stop()


def test_unregister_is_scoped_to_owner_and_channel(local_bridge):
    wake = lambda: None
    outbox.register_executor(OWNER, wake, channel='wechat')
    outbox.register_executor(OWNER + 1, wake, channel='wechat')
    outbox.register_executor(OWNER, wake, channel='qq')

    assert outbox.unregister_executor(OWNER, lambda: None, channel='wechat') is False
    assert outbox.local_executor(OWNER, 'wechat')
    assert outbox.unregister_executor(OWNER, wake, channel='wechat') is True
    assert not outbox.local_executor(OWNER, 'wechat')
    assert outbox.local_executor(OWNER + 1, 'wechat')
    assert outbox.local_executor(OWNER, 'qq')
    assert outbox.unregister_executor(OWNER, wake, channel='wechat') is False
    assert outbox.local_executor(OWNER + 1, 'wechat')
    assert outbox.local_executor(OWNER, 'qq')


def test_an_old_session_cannot_unregister_a_replacement_bridge(local_bridge, store):
    entered, release = threading.Event(), threading.Event()

    class SlowFailure(FailedPoll):
        def run(self, sink):
            entered.set()
            assert release.wait(2)
            super().run(sink)

    _enabled(store)
    session = BotSession(OWNER, 'wechat', store=store, transport=SlowFailure())
    session.start()
    try:
        assert entered.wait(2)
        calls = []
        replacement = lambda: calls.append('replacement')
        outbox.register_executor(OWNER, replacement, channel='wechat')
        release.set()
        session._threads[0].join(2)
        assert not session._threads[0].is_alive()
        assert outbox.bridge_state(OWNER, 'wechat') == 'running'
        assert session.stop()
        assert outbox.bridge_state(OWNER, 'wechat') == 'running'
        assert outbox.wake_local_executors(OWNER, 'wechat')
        assert calls == ['replacement']
    finally:
        release.set()
        session.stop()


def test_late_poller_exit_cannot_unregister_replacement_after_stop(local_bridge, store):
    entered, release = threading.Event(), threading.Event()

    class SlowFailure(FailedPoll):
        def run(self, sink):
            entered.set()
            assert release.wait(2)
            super().run(sink)

    _enabled(store)
    session = BotSession(OWNER, 'wechat', store=store, transport=SlowFailure())
    session.start()
    try:
        assert entered.wait(2)
        session.request_stop()
        calls = []
        replacement = lambda: calls.append('replacement')
        outbox.register_executor(OWNER, replacement, channel='wechat')
        release.set()
        session._threads[0].join(2)
        assert not session._threads[0].is_alive()
        assert session.stop()
        assert outbox.wake_local_executors(OWNER, 'wechat')
        assert calls == ['replacement']
    finally:
        release.set()
        session.stop()


def test_route_exhaustion_then_recovery_reconciles_a_new_wechat_session(
        local_bridge, store, router, monkeypatch):
    from lib import proxy
    from lib.channels.bots import supervisor
    from lib.channels.wechat.transport import WeChatTransport
    from lib.http_transport.outbound import RequestNetworkPolicy, send_routed_request
    from lib.network_routes import Route

    _enabled(store)
    monkeypatch.setattr(supervisor, '_credential_present', lambda _account: True)
    routes = [Route('a', 'fake route a', 'proxy', proxy_url='http://127.0.0.1:1'),
              Route('b', 'fake route b', 'proxy', proxy_url='http://127.0.0.1:2')]
    monkeypatch.setattr(proxy, 'network_route_candidates', lambda *_args, **_kwargs: list(routes))
    reports = []
    monkeypatch.setattr(proxy, 'report_network_route',
                        lambda _url, route, ok, *_a, **_kw: reports.append((route.route_id, ok)))
    wire_calls, release, recovered = [], threading.Event(), threading.Event()
    enabled = {'b': False}

    def wire(_request, **kwargs):
        node = 'a' if kwargs['proxies']['https'].endswith(':1') else 'b'
        wire_calls.append(node)
        if not enabled.get(node, False):
            raise requests.exceptions.ConnectTimeout('synthetic connect failure')
        answer = requests.Response()
        answer.status_code = 200
        return answer

    def http(_method, _url, **_kwargs):
        if recovered.is_set():
            release.wait(2)
            return 200, {}
        prepared = requests.Request('POST', 'https://fake-wechat.invalid/poll').prepare()
        send_routed_request(wire, prepared, policy=RequestNetworkPolicy())
        recovered.set()
        return 200, {}

    made = []

    def factory(owner, channel, *, store):
        transport = WeChatTransport(lambda: 'synthetic', api_base='https://fake-wechat.invalid', http=http)
        session = BotSession(owner, channel, store=store, transport=transport)
        made.append(session)
        return session

    try:
        assert supervisor.reconcile_owner(OWNER, 'wechat', store=store, session_factory=factory) == 'started'
        assert made[0].stopped.wait(2)
        made[0]._threads[0].join(2)
        assert isinstance(made[0].outcome(), NetworkRoutesExhausted)
        assert wire_calls == ['a', 'b']
        assert outbox.bridge_state(OWNER, 'wechat') == 'not_hosted'
        assert store.account('wechat')['status']['state'] == 'error'

        enabled['b'] = True
        assert supervisor.reconcile_owner(OWNER, 'wechat', store=store, session_factory=factory) == 'started'
        assert recovered.wait(2)
        eventually(lambda: store.account('wechat')['status']['state'] == 'connected')
        assert wire_calls == ['a', 'b', 'a', 'b']
        assert reports == [('a', False), ('b', False), ('a', False), ('b', True)]
        assert outbox.bridge_state(OWNER, 'wechat') == 'running'
    finally:
        release.set()
        supervisor.stop_bot_sessions()
