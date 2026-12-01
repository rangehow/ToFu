"""Executable contract for upstream proxy-node rotation (docs/NETWORK.md).

Covers the four decisions the action must make: probe, choose, verify and
refuse to switch.  A working selection is never moved; an unverified candidate
is never selected; a failed post-switch verification rolls back; every
candidate failing produces an owner report and leaves the selector untouched.
"""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import urllib.parse

import pytest

from lib.network_routes import ProbeResult, Route
from lib.http_transport.proxy_rotation import (
    LocalController,
    MihomoController,
    MihomoError,
    NodeProbe,
    RotationError,
    _normalize_controller_url,
    resolve_target_group,
    rotate_proxy_node,
    verify_through_shared_route,
)

pytestmark = pytest.mark.unit

TARGET = 'https://chatgpt.com/'
GROUP = 'AI订阅'


class FakeController:
    base_url = 'http://127.0.0.1:19090'

    def __init__(self, members, delays, *, now=None, rules=None,
                 group_type='Selector', select_errors=None):
        self.members = list(members)
        self.delays = dict(delays)
        self.now = now if now is not None else self.members[0]
        self.rules_list = rules or []
        self.group_type = group_type
        self.select_errors = list(select_errors or [])
        self.selects = []
        self.delay_calls = []
        self.fail_select_silently = False

    def group(self, name):
        return {
            'name': name,
            'type': self.group_type,
            'all': list(self.members),
            'now': self.now,
        }

    def proxies(self):
        proxies = {name: {'type': 'Vless', 'udp': True} for name in self.members}
        proxies[GROUP] = {
            'type': self.group_type,
            'all': list(self.members),
            'now': self.now,
        }
        return proxies

    def rules(self):
        return self.rules_list

    def probe_node(self, node, probe_url):
        self.delay_calls.append((node, probe_url))
        outcome = self.delays.get(node)
        if isinstance(outcome, Exception):
            return NodeProbe(node, False, None, str(outcome))
        if isinstance(outcome, str):
            return NodeProbe(node, False, None, outcome)
        if outcome is None:
            return NodeProbe(node, False, None, 'HTTP 504 {"message":"Timeout"}')
        return NodeProbe(node, True, float(outcome), '')

    def select(self, group, node):
        if self.select_errors:
            error = self.select_errors.pop(0)
            if error is not None:
                raise error
        self.selects.append(node)
        if not self.fail_select_silently:
            self.now = node


def _ok_verifier(_url):
    return ProbeResult('ok', 120.0, 200)


def _fail_verifier(_url):
    return ProbeResult('network_fail')


def _three_nodes():
    return ['🇺🇸美国高速01|CTCU|0.1x', '🇬🇧英国伦敦01|CTCU|0.1x',
            '🇯🇵日本高速04|BGP|CUCM']


def test_healthy_current_selection_is_never_moved(monkeypatch):
    audits = []
    monkeypatch.setattr('lib.http_transport.proxy_rotation.audit_log',
                        lambda event, **details: audits.append((event, details)))
    members = _three_nodes()
    controller = FakeController(members, {members[0]: 90})

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=_fail_verifier)

    assert report.ok
    assert report.skipped_reason == 'current_healthy'
    assert report.chosen == members[0]
    assert report.would_apply is False
    assert controller.selects == []
    assert controller.delay_calls == [(members[0], TARGET)]
    event, details = audits[-1]
    assert event == 'proxy_node_rotation'
    assert details['skipped_reason'] == 'current_healthy'


def test_dry_run_is_default_and_never_selects():
    members = _three_nodes()
    controller = FakeController(members, {members[0]: 'Timeout', members[2]: 115})

    report = rotate_proxy_node(TARGET, group=GROUP, controller=controller,
                               verifier=_ok_verifier)

    assert report.dry_run is True
    assert report.would_apply is True
    assert report.ok
    assert report.chosen == members[2]
    assert report.applied is False
    assert report.verified is False
    assert controller.selects == []
    assert 'dry-run' in report.summary()


def test_first_verified_candidate_is_applied_then_verified():
    members = _three_nodes()
    controller = FakeController(
        members,
        {members[0]: 'Timeout', members[1]: 'Timeout', members[2]: 115},
    )
    verified_urls = []

    def verifier(url):
        verified_urls.append(url)
        return ProbeResult('ok', 210.0, 200)

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=verifier)

    assert report.ok
    assert report.applied is True
    assert report.verified is True
    assert report.rolled_back is False
    assert report.chosen == members[2]
    assert controller.selects == [members[2]]
    assert controller.now == members[2]
    assert verified_urls == [TARGET]
    assert [probe.name for probe in report.probes] == members[1:]
    assert 'switched' in report.summary()


def test_failed_candidates_are_never_selected():
    members = _three_nodes()
    controller = FakeController(members, {members[0]: 'Timeout'})
    applied = []
    controller.select = lambda group, node: applied.append((group, node))

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=_ok_verifier)

    assert not report.ok
    assert report.failure == 'all_candidates_failed'
    assert applied == []
    assert report.applied is False
    assert len(report.probes) == 2
    assert all(not probe.ok for probe in report.probes)


def test_all_candidates_failed_reports_each_reason_and_keeps_selection(monkeypatch):
    audits = []
    monkeypatch.setattr('lib.http_transport.proxy_rotation.audit_log',
                        lambda event, **details: audits.append((event, details)))
    members = _three_nodes()
    controller = FakeController(members, {members[0]: 'Timeout'})

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=_ok_verifier)

    assert report.failure == 'all_candidates_failed'
    assert controller.now == members[0]
    summary = report.summary()
    assert members[1] in summary and members[2] in summary
    assert 'Timeout' in summary
    assert 'current selection remains' in summary
    assert audits[-1][1]['failure'] == 'all_candidates_failed'
    assert audits[-1][1]['previous'] == members[0]


def test_post_switch_verification_failure_rolls_back():
    members = _three_nodes()
    controller = FakeController(members, {members[0]: 'Timeout', members[1]: 80})

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=_fail_verifier)

    assert not report.ok
    assert report.failure == 'no_candidate_passed_verification'
    assert report.applied is True
    assert report.verified is False
    assert report.rolled_back is True
    assert controller.selects == [members[1], members[0]]
    assert controller.now == members[0]
    assert report.verification_attempts == [{
        'node': members[1],
        'verified': False,
        'detail': 'verdict=network_fail status=0 latency_ms=0',
    }]
    assert 'rolled back' in report.summary()


def test_apply_failure_attempts_rollback_and_keeps_previous():
    members = _three_nodes()
    controller = FakeController(
        members,
        {members[0]: 'Timeout', members[1]: 80},
        select_errors=[RuntimeError('controller connection reset')],
    )

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=_ok_verifier)

    assert not report.ok
    assert report.failure.startswith('apply_failed')
    assert report.applied is False
    assert report.rolled_back is True
    assert controller.selects == [members[0]]
    assert controller.now == members[0]


def test_rollback_failure_is_explicit():
    members = _three_nodes()
    controller = FakeController(
        members,
        {members[0]: 'Timeout', members[1]: 80},
        select_errors=[None, RuntimeError('rollback refused')],
    )

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=_fail_verifier)

    assert not report.ok
    assert report.failure == 'rollback_failed'
    assert report.applied is True
    assert report.rolled_back is False
    assert controller.now == members[1]
    assert 'rolled back' not in report.summary()
    assert 'may still be' in report.summary()


def test_end_to_end_failure_tries_the_next_probed_candidate():
    members = _three_nodes()
    controller = FakeController(
        members,
        {members[0]: 'Timeout', members[1]: 80, members[2]: 115},
    )
    answers = [_fail_verifier, _ok_verifier]

    def verifier(url):
        return answers.pop(0)(url)

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=verifier)

    assert report.ok
    assert report.chosen == members[2]
    assert report.verified is True
    assert report.rolled_back is False
    assert controller.selects == [members[1], members[0], members[2]]
    assert controller.now == members[2]
    assert [attempt['node'] for attempt in report.verification_attempts] == [
        members[1], members[2]]
    assert [attempt['verified'] for attempt in report.verification_attempts] == [
        False, True]


def test_selection_not_applied_rolls_back():
    members = _three_nodes()
    controller = FakeController(members, {members[0]: 'Timeout', members[1]: 80})
    controller.fail_select_silently = True

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=False,
                               controller=controller, verifier=_ok_verifier)

    assert not report.ok
    assert report.failure.startswith('selection_not_applied')
    assert report.rolled_back is True
    assert controller.now == members[0]


def test_rule_discovery_returns_selector_group():
    rules = [
        {'type': 'DomainSuffix', 'payload': 'openai.com', 'proxy': 'AI订阅'},
        {'type': 'DomainSuffix', 'payload': 'chatgpt.com', 'proxy': 'AI订阅'},
        {'type': 'Match', 'payload': '', 'proxy': 'DIRECT'},
    ]
    controller = FakeController(_three_nodes(), {}, rules=rules)

    assert resolve_target_group(controller, TARGET) == 'AI订阅'


def test_rule_discovery_refuses_direct_route():
    rules = [{'type': 'DomainSuffix', 'payload': 'chatgpt.com', 'proxy': 'DIRECT'}]
    controller = FakeController(_three_nodes(), {}, rules=rules)

    with pytest.raises(RotationError, match='no selector node'):
        resolve_target_group(controller, TARGET)


def test_rule_discovery_refuses_unknown_rule_type_before_match():
    rules = [
        {'type': 'GeoSite', 'payload': 'openai', 'proxy': 'AI订阅'},
        {'type': 'Match', 'payload': '', 'proxy': 'AI订阅'},
    ]
    controller = FakeController(_three_nodes(), {}, rules=rules)

    with pytest.raises(RotationError, match='unsupported rule type'):
        resolve_target_group(controller, TARGET)


def test_rule_discovery_refuses_ip_rule_before_match():
    rules = [
        {'type': 'GeoIP', 'payload': 'CN', 'proxy': 'DIRECT'},
        {'type': 'Match', 'payload': '', 'proxy': 'AI订阅'},
    ]
    controller = FakeController(_three_nodes(), {}, rules=rules)

    with pytest.raises(RotationError, match='IP rule'):
        resolve_target_group(controller, TARGET)


def test_rule_discovery_refuses_non_selector_group():
    rules = [{'type': 'DomainSuffix', 'payload': 'chatgpt.com', 'proxy': '自动选择'}]
    controller = FakeController(_three_nodes(), {}, rules=rules,
                                group_type='URLTest')

    with pytest.raises(RotationError, match='only a Selector'):
        resolve_target_group(controller, TARGET)


def test_verify_uses_the_shared_proxy_route(monkeypatch):
    seen = {}

    def fake_specs(url, scope=None):
        assert scope == 'global'
        return [
            Route('direct', 'direct', 'direct'),
            Route('env:g1', 'environment proxy', 'proxy',
                  proxy_url='http://127.0.0.1:17890'),
        ]

    def fake_probe(url, route):
        seen['url'] = url
        seen['route'] = route
        return ProbeResult('ok', 33.0, 200)

    monkeypatch.setattr('lib.proxy.network_route_specs', fake_specs)
    monkeypatch.setattr('lib.network_routes.probe_route', fake_probe)

    result = verify_through_shared_route(TARGET)

    assert result.ok
    assert seen['url'] == TARGET
    assert seen['route'].route_id == 'env:g1'


def test_no_configured_proxy_route_is_a_refusal(monkeypatch):
    monkeypatch.setattr(
        'lib.proxy.network_route_specs',
        lambda url, scope=None: [Route('direct', 'direct', 'direct')])

    with pytest.raises(RotationError, match='no configured proxy route'):
        verify_through_shared_route(TARGET)


def test_controller_rejects_non_loopback_address():
    with pytest.raises(ValueError, match='must be loopback'):
        MihomoController('http://203.0.113.9:9090', 's3cret')


def test_wildcard_bind_address_is_reached_over_loopback():
    assert _normalize_controller_url('0.0.0.0:19090') == 'http://127.0.0.1:19090'


def test_secret_never_reaches_repr_report_or_audit(monkeypatch):
    audits = []
    monkeypatch.setattr('lib.http_transport.proxy_rotation.audit_log',
                        lambda event, **details: audits.append((event, details)))
    members = _three_nodes()
    controller = FakeController(members, {members[0]: 'Timeout', members[1]: 80})
    controller._secret = 's3cret-token'

    report = rotate_proxy_node(TARGET, group=GROUP, dry_run=True,
                               controller=controller, verifier=_ok_verifier)

    assert 's3cret-token' not in repr(controller)
    assert 's3cret-token' not in json.dumps(report.as_dict(), ensure_ascii=False)
    assert 's3cret-token' not in json.dumps(audits[-1][1], ensure_ascii=False)
    assert MihomoController('http://127.0.0.1:9090', 's3cret-token').__repr__() \
        .find('s3cret-token') == -1


def test_local_controller_repr_redacts_secret():
    discovered = LocalController(
        base_url='http://127.0.0.1:19090', secret='s3cret-token',
        config_path='/tmp/config.yaml', pid=1)
    assert 's3cret-token' not in repr(discovered)


class _ControllerHandler(BaseHTTPRequestHandler):
    state = None

    def log_message(self, *args):
        return

    def _json(self, code, payload):
        body = json.dumps(payload).encode('utf-8')
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = urllib.parse.urlsplit(self.path).path
        state = self.state
        if path == '/rules':
            if state.get('rules_payload') is not None:
                return self._json(200, state['rules_payload'])
            return self._json(200, {'rules': [
                {'type': 'DomainSuffix', 'payload': 'chatgpt.com', 'proxy': 'G'}]})
        if path == '/proxies':
            return self._json(200, {'proxies': state['proxies']()})
        if path == '/proxies/G':
            return self._json(200, {
                'name': 'G', 'type': 'Selector',
                'all': list(state['members']), 'now': state['now']})
        if path.startswith('/proxies/') and path.endswith('/delay'):
            node = urllib.parse.unquote(path[len('/proxies/'):-len('/delay')])
            if node == 'bad':
                return self._json(200, {'delay': 50})
            return self._json(504, {'message': 'Timeout'})
        return self._json(404, {'message': 'not found'})

    def do_PUT(self):
        length = int(self.headers.get('Content-Length') or 0)
        body = json.loads(self.rfile.read(length) or b'{}')
        self.state['selects'].append(body['name'])
        self.state['now'] = body['name']
        self.send_response(204)
        self.end_headers()


def _serve_controller():
    state = {
        'members': ['dead', 'bad'],
        'now': 'dead',
        'selects': [],
    }
    state['proxies'] = lambda: {
        'dead': {'type': 'Vless'},
        'bad': {'type': 'Vless'},
        'G': {'type': 'Selector', 'all': list(state['members']),
              'now': state['now']},
    }
    handler = type('Handler', (_ControllerHandler,), {'state': state})
    server = ThreadingHTTPServer(('127.0.0.1', 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, state


def test_real_http_controller_applies_verified_node():
    server, state = _serve_controller()
    try:
        controller = MihomoController(
            f'http://127.0.0.1:{server.server_address[1]}')
        report = rotate_proxy_node(TARGET, group='G', dry_run=False,
                                   controller=controller, verifier=_ok_verifier)
        assert report.ok
        assert report.chosen == 'bad'
        assert report.verified is True
        assert state['selects'] == ['bad']
        assert state['now'] == 'bad'
    finally:
        server.shutdown()
        server.server_close()


def test_real_http_controller_rolls_back_failed_verification():
    server, state = _serve_controller()
    try:
        controller = MihomoController(
            f'http://127.0.0.1:{server.server_address[1]}')
        report = rotate_proxy_node(TARGET, group='G', dry_run=False,
                                   controller=controller, verifier=_fail_verifier)
        assert report.failure == 'no_candidate_passed_verification'
        assert report.rolled_back is True
        assert state['selects'] == ['bad', 'dead']
        assert state['now'] == 'dead'
    finally:
        server.shutdown()
        server.server_close()


def test_report_round_trips_as_json():
    members = _three_nodes()
    controller = FakeController(members, {members[0]: 'Timeout', members[1]: 80})
    report = rotate_proxy_node(TARGET, group=GROUP, controller=controller,
                               verifier=_ok_verifier)
    decoded = json.loads(json.dumps(report.as_dict(), ensure_ascii=False))
    assert decoded['group'] == GROUP
    assert decoded['chosen'] == members[1]
    assert decoded['dry_run'] is True


def test_real_http_controller_reads_large_rules_table_over_one_mib():
    """Real mihomo /rules tables routinely exceed 2 MiB (~10k rules).

    Regression for the 1 MiB response truncation that broke MachineEgress
    auto-repair with 'GET /rules returned non-JSON'.
    """
    server, state = _serve_controller()
    large_rules = [
        {'type': 'DomainSuffix', 'payload': f'example-rule-{i:05d}.example.com', 'proxy': 'G'}
        for i in range(18_000)
    ]
    payload = {'rules': large_rules}
    assert len(json.dumps(payload).encode('utf-8')) > 1_048_576
    state['rules_payload'] = payload
    try:
        controller = MihomoController(
            f'http://127.0.0.1:{server.server_address[1]}')
        rules = controller.rules()
        assert len(rules) == 18_000
        assert rules[-1]['payload'] == 'example-rule-17999.example.com'
        with pytest.raises(MihomoError, match='exceeded 1024 byte limit'):
            controller._request('GET', '/rules', max_bytes=1024)
    finally:
        server.shutdown()
        server.server_close()
