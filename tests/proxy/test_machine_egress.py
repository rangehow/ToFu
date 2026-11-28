"""Machine proxy explanation and non-intrusive repair (docs/NETWORK.md).

The contract: Tofu may read the local mihomo controller and inject a loopback
listener into its *running* configuration, but it must never write the user's
proxy config file. Repair must be safe when the rule is opaque, must not move a
healthy selector, and must leave the existing selection intact.
"""
from __future__ import annotations

import threading
import time

import pytest
import yaml

from lib.network_routes import ProbeResult
from lib.http_transport import local_proxy
from lib.http_transport.local_proxy import (
    LISTENER_NAME,
    LISTENER_PORT,
    LISTENER_URL,
    explain,
    fallback_route,
    repair,
)

pytestmark = pytest.mark.unit

TARGET = 'https://openws.work.weixin.qq.com/'
GROUP = 'PROXY'
NODE = 'node-1'


class FakeController:
    base_url = 'http://127.0.0.1:19090'

    def __init__(self, rules, proxies, delays, *, group_type='Selector'):
        self.rules_list = rules
        self.proxies_map = proxies
        self.delays = dict(delays)
        self.group_type = group_type
        self.payloads = []
        self.selects = []
        self.patched = []
        self.listener_ready = False

    def rules(self):
        return self.rules_list

    def proxies(self):
        return self.proxies_map

    def group(self, name):
        info = self.proxies_map.get(name) or {}
        if not info.get('all'):
            raise AssertionError(f'{name} is not a group')
        return info

    def probe_node(self, node, probe_url):
        outcome = self.delays.get(node)
        if isinstance(outcome, Exception):
            return local_proxy.NodeProbe(node, False, None, str(outcome))
        if isinstance(outcome, str):
            return local_proxy.NodeProbe(node, False, None, outcome)
        if outcome is None:
            return local_proxy.NodeProbe(node, False, None, 'timeout')
        return local_proxy.NodeProbe(node, True, float(outcome), '')

    def select(self, group, node):
        self.selects.append((group, node))
        self.proxies_map[group]['now'] = node

    def put_config(self, payload, *, force=False):
        self.payloads.append(payload)
        self.listener_ready = True

    def config(self):
        return {'mode': 'rule', 'log-level': 'info'}

    def patch_config(self, **fields):
        self.patched.append(fields)


def _paths(*, rule_proxy='DIRECT', fallback=GROUP, extra_rules=()):
    rules = list(extra_rules)
    rules.append({'index': len(rules), 'type': 'DomainSuffix',
                  'payload': 'qq.com', 'proxy': rule_proxy})
    rules.append({'index': len(rules), 'type': 'Match', 'payload': '', 'proxy': fallback})
    return rules


def _proxies():
    return {
        GROUP: {'type': 'Selector', 'all': [NODE], 'now': NODE},
        NODE: {'type': 'Vless'},
    }


def _probe(*, direct_ok=False, listener_ok=True, seen=None):
    def probe(url, route):
        if seen is not None:
            seen.append((url, route.proxy_url))
        if route.mode == 'direct':
            return ProbeResult('ok' if direct_ok else 'network_fail')
        if route.proxy_url and f':{LISTENER_PORT}' in route.proxy_url:
            return ProbeResult('ok' if listener_ok else 'network_fail', 40.0, 200)
        return ProbeResult('network_fail')
    return probe


def _config(tmp_path):
    path = tmp_path / 'config.yaml'
    path.write_text(
        'mixed-port: 17890\n'
        'proxies:\n'
        '  - name: node-1\n'
        '    type: vless\n'
        'proxy-groups:\n'
        '  - name: PROXY\n'
        '    type: select\n'
        '    proxies: [node-1]\n'
        'authentication:\n'
        '  - tofu:secret\n'
        'rules:\n'
        '  - DOMAIN-SUFFIX,qq.com,DIRECT\n'
        '  - MATCH,PROXY\n',
        encoding='utf-8',
    )
    return path


def test_explain_reports_a_dead_direct_rule_and_a_reachable_default_group():
    controller = FakeController(
        _paths(), _proxies(), {GROUP: 53.0},
    )

    explanation = explain(TARGET, controller=controller, probe=_probe())

    assert explanation.rule is not None
    assert explanation.rule.type == 'DomainSuffix'
    assert explanation.rule.payload == 'qq.com'
    assert explanation.rule.direct is True
    assert explanation.group == ''
    assert explanation.fallback_group == GROUP
    assert explanation.fallback_ok is True
    assert explanation.direct_ok is False
    assert explanation.verdict == 'rule_direct_dead'
    assert 'sends it to' in explanation.detail


def test_repair_injects_listener_into_runtime_config_without_writing_the_file(tmp_path, monkeypatch):
    path = _config(tmp_path)
    before = path.read_bytes()
    controller = FakeController(_paths(), _proxies(), {GROUP: 53.0})
    monkeypatch.setattr(local_proxy, '_listener_ready', lambda: controller.listener_ready)
    local_proxy.reset()

    report = repair(TARGET, controller=controller, config_path=str(path),
                    probe=_probe(listener_ok=True))

    assert report.listener is True
    assert report.verified is True
    assert report.verdict == 'repaired'
    assert len(controller.payloads) == 1
    payload = yaml.safe_load(controller.payloads[0])
    listeners = payload['listeners']
    assert len(listeners) == 1
    assert listeners[0]['name'] == LISTENER_NAME
    assert listeners[0]['port'] == LISTENER_PORT
    assert listeners[0]['listen'] == '127.0.0.1'
    assert listeners[0]['proxy'] == GROUP
    assert path.read_bytes() == before
    assert controller.selects == []  # the selector was already on its node
    assert controller.patched == [{'mode': 'rule', 'log-level': 'info'}]

    route = fallback_route(TARGET)
    assert route is not None
    assert route.proxy_url == f'http://tofu:secret@127.0.0.1:{LISTENER_PORT}'
    local_proxy.reset()


def test_a_reject_rule_is_never_bypassed():
    controller = FakeController(_paths(rule_proxy='REJECT'), _proxies(), {GROUP: 53.0})

    report = repair(TARGET, controller=controller, probe=_probe(listener_ok=True))

    assert report.verdict == 'rule_rejected'
    assert controller.payloads == []


def test_repair_leaves_a_working_direct_path_alone(tmp_path, monkeypatch):
    path = _config(tmp_path)
    controller = FakeController(_paths(), _proxies(), {GROUP: 53.0})
    monkeypatch.setattr(local_proxy, '_listener_ready', lambda: controller.listener_ready)
    local_proxy.reset()

    report = repair(TARGET, controller=controller, config_path=str(path),
                    probe=_probe(direct_ok=True))

    assert report.listener is False
    assert controller.payloads == []
    assert fallback_route(TARGET) is None


def test_a_dead_selector_is_reported_without_moving_it():
    controller = FakeController(
        _paths(rule_proxy=GROUP, fallback=''),
        _proxies(),
        {GROUP: 'timeout'},
    )

    report = repair(TARGET, controller=controller, dry_run=False,
                    probe=_probe(direct_ok=False, listener_ok=False))

    assert report.verdict == 'no_working_egress'
    assert controller.selects == []


def test_an_opaque_earlier_rule_is_reported_as_uncertain():
    controller = FakeController(
        _paths(rule_proxy=GROUP, fallback='', extra_rules=(
            {'index': 0, 'type': 'GeoIP', 'payload': 'CN', 'proxy': 'DIRECT'},
        )),
        _proxies(),
        {GROUP: 'timeout'},
    )
    explanation = explain(TARGET, controller=controller, probe=_probe())

    assert explanation.rule is not None
    assert explanation.rule.uncertain is True
    report = repair(TARGET, controller=controller, probe=_probe(listener_ok=False))
    assert report.verdict == 'no_working_egress'
    assert controller.selects == []


def test_route_exhaustion_repairs_one_origin_once(monkeypatch):
    local_proxy.reset()
    started = threading.Event()
    release = threading.Event()
    calls = []

    def fake_repair(url):
        calls.append(url)
        started.set()
        release.wait(2)

    monkeypatch.setattr(local_proxy, 'repair', fake_repair)
    monkeypatch.setattr(local_proxy, '_is_external', lambda url: True)

    local_proxy.note_route_exhaustion('https://example.com/a')
    assert started.wait(2)
    local_proxy.note_route_exhaustion('https://example.com/b')
    release.set()
    deadline = time.time() + 2
    while local_proxy._inflight and time.time() < deadline:
        time.sleep(0.01)

    assert calls == ['https://example.com/a']
    local_proxy.reset()


def test_exhausted_request_notifies_machine_egress(monkeypatch):
    calls = []
    monkeypatch.setattr('lib.proxy.network_route_candidates', lambda *a, **k: [])
    monkeypatch.setattr('lib.http_transport.local_proxy.note_route_exhaustion',
                        lambda url: calls.append(url))
    import requests
    from lib.http_transport.connection_setup import NetworkRoutesExhausted
    from lib.http_transport.outbound import RequestNetworkPolicy, send_routed_request

    prepared = requests.Request('GET', 'https://example.com/').prepare()
    with pytest.raises(NetworkRoutesExhausted):
        send_routed_request(lambda request, **kwargs: None, prepared,
                            policy=RequestNetworkPolicy())
    assert calls == ['https://example.com/']


def test_fallback_route_joins_the_shared_route_plan(monkeypatch):
    from lib import proxy

    local_proxy.reset()
    local_proxy._activate(GROUP)
    monkeypatch.setattr(proxy, 'get_proxy_config', lambda: {})
    for name in ('HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY',
                 'http_proxy', 'https_proxy', 'all_proxy'):
        monkeypatch.delenv(name, raising=False)

    routes = proxy.network_route_specs('https://example.com/')

    assert any(route.proxy_url == LISTENER_URL for route in routes)
    local_proxy.reset()
