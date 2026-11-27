"""Synthetic, offline regression for browser URL display boundaries.

The browser transport and credential set are fakes; registry lookup, browser
access, handler dispatch, early presentation, settlement and model projection
are the production path. No live browser, credential store or network is used.
"""
from __future__ import annotations

import json
import socket
import threading
import uuid
from collections import OrderedDict

import pytest

pytestmark = pytest.mark.unit

OWNER = '4198'
DEVICE = 'synthetic-browser'
KNOWN = 'KNOWN_SYNTHETIC_CREDENTIAL'
CODE = 'CODE_SECRET'
STATE = 'STATE_SECRET'
URL = f'https://a.test/?code={CODE}&state={STATE}&page=2'


@pytest.fixture
def browser_world(tmp_path, monkeypatch):
    import lib.browser._resolve as resolve
    import lib.browser.access as access
    import lib.browser.dispatch as dispatch
    import lib.browser.protocol as protocol
    import lib.browser.queue as queue
    import lib.browser.tool_runtime as runtime_module
    import lib.tasks_pkg.executor._finalize as finalize
    import lib.tools.result_value as result_value
    import lib.tasks_pkg.tool_dispatch._heartbeat as heartbeat
    import lib.tasks_pkg.tool_dispatch._pipeline as pipeline
    from lib.tool_results import credential_redaction
    from lib.tool_results.credential_redaction import KnownCredentialRedactor
    original_redactor_factory = credential_redaction.known_credential_redactor

    monkeypatch.setenv('HOME', str(tmp_path))
    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path))
    def no_network(*args, **kwargs):
        raise AssertionError('network forbidden in synthetic browser test')
    monkeypatch.setattr(socket.socket, 'connect', no_network)
    monkeypatch.setattr(socket, 'create_connection', no_network)
    def no_storage(*args, **kwargs):
        raise RuntimeError('synthetic canonical retention unavailable')
    monkeypatch.setattr(result_value, 'persist_result', no_storage)
    monkeypatch.setattr(resolve, '_work_tabs', OrderedDict())
    from lib.browser import tab_titles
    tab_titles._reset_for_tests()

    # The known set is synthetic and deliberately does not include CODE/STATE.
    redactor = KnownCredentialRedactor.build([('test', KNOWN)])
    monkeypatch.setattr(
        'lib.tool_results.credential_redaction.known_credential_redactor',
        lambda **kwargs: redactor)
    monkeypatch.setattr(access, 'get_access_policy', lambda owner: {
        'read_denied_domains': ['denied.example'], 'write_grants': [
            {'domain': 'a.test', 'client_id': DEVICE, 'profile': 'synthetic'}]})
    monkeypatch.setattr(access, 'grant_write', lambda *a, **kw: pytest.fail('unexpected permission change'))
    monkeypatch.setattr(queue, 'get_connected_clients', lambda owner_user_id: (
        [{'client_id': world['device']}] if str(owner_user_id) == world['owner'] else []))
    monkeypatch.setattr(queue, 'client_owner_user_id', lambda client_id: world['owner'])
    monkeypatch.setattr(queue, 'wait_for_connected_clients', lambda **kwargs: [])
    monkeypatch.setattr(protocol, 'client_protocol', lambda client_id: {
        'client_id': client_id, 'profile': 'synthetic'})
    from lib.search import url_access
    blocked_url_message = url_access.blocked_url_message
    monkeypatch.setattr(url_access, 'blocked_url_message', lambda url, **kwargs: None)
    monkeypatch.setattr(url_access, '_entries', lambda: [])

    events = []
    def record(_task, event):
        events.append(dict(event))
    for module in (finalize, heartbeat, pipeline):
        monkeypatch.setattr(module, 'append_event', record, raising=False)

    world = {'tabs': [{'id': 7, 'title': 'T 示例', 'url': URL}],
             'calls': [], 'events': events, 'owner': OWNER, 'device': DEVICE,
             'script': {}, 'blocked_url_message': blocked_url_message,
             'original_redactor_factory': original_redactor_factory}

    def send(command, params=None, timeout=None, **route):
        world['calls'].append((command, params, route))
        assert route['owner_user_id'] == world['owner'] and route['client_id'] == world['device']
        if command in world['script']:
            entry = world['script'][command]
            return entry(params) if callable(entry) else entry
        if command == 'list_tabs':
            if 'raw_tabs' in world:
                return world['raw_tabs'], None
            return list(world['tabs']), None
        if command == 'navigate':
            return {'id': params['tabId'], 'url': params['url'], 'status': 'complete'}, None
        if command == 'create_tab':
            return {'id': 31, 'url': params['url']}, None
        if command == 'wait_for_element':
            return {'found': True}, None
        if command == 'click_element':
            if world.get('next_url'):
                world['tabs'][0] = dict(world['tabs'][0], url=world['next_url'])
            return {'clicked': True, 'tag': 'button', 'text': 'Continue'}, None
        raise AssertionError(f'unexpected fake command: {command}')

    monkeypatch.setattr(queue, 'send_browser_command', send)
    def runtime_factory(**kwargs):
        return runtime_module.BrowserToolRuntime(sender=send, **kwargs)
    monkeypatch.setattr(dispatch, 'BrowserToolRuntime', runtime_factory)
    return world, redactor


class _Sink:
    def __init__(self):
        self.results = {}

    def capture(self, call_id, value):
        self.results[call_id] = value


def _run(world, name='browser_list_tabs', args=None, envelope='legacy', owner=OWNER, device=DEVICE,
         task_extra=None):
    from lib.tasks_pkg.executor import tool_registry
    from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline
    from lib.tasks_pkg.tool_display import _build_tool_round_entry

    args = args or {}
    call_id = uuid.uuid4().hex
    task = {'id': 'synthetic-' + call_id, 'convId': '', '_userId': int(owner),
            'status': 'running', 'aborted': False, '_transientRuntime': True,
            'model': 'test-model', 'events': [], 'events_lock': threading.Lock(),
            '_dispatch_heartbeat': 0.0, '_t_last_event': 0.0, '_attended': False,
            'config': {'tools': {'resultEnvelope': envelope}}}
    task.update(task_extra or {})
    serialized_args = json.dumps(args, ensure_ascii=False)
    _, row, world['start_event'] = _build_tool_round_entry(
        name, args, call_id, serialized_args, 1, False, task=task)
    assert tool_registry.lookup(name, row) is not None, 'real browser handler must be registered'
    call = {'id': call_id, 'type': 'function', 'function': {
        'name': name, 'arguments': serialized_args}}
    parsed = (call, name, call_id, args, row['roundNum'], row, None)
    sink = _Sink()
    messages = []
    world['events'].clear()
    execute_tool_pipeline(
        task, [parsed], cfg={'autoApply': True, 'browserClientId': device},
        project_path=None, project_enabled=False, tool_list=[], messages=messages,
        all_search_results_text=[], round_num=0, model='test-model',
        internal_result_sink=sink)
    return row, list(world['events']), messages, sink.results[call_id]


def _surfaces(row, events, messages, canonical):
    early = [event for event in events if event.get('type') == 'tool_result']
    assert len(early) == 1, events
    assert len(messages) == 1 and messages[0]['role'] == 'tool', messages
    assert canonical.text(), 'capture must be real, not an empty fake'
    return {
        'early_event': json.dumps(early[0], ensure_ascii=False),
        'model': str(messages[0]['content']),
        'canonical': canonical.text(),
    }


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
@pytest.mark.parametrize('surface', ['early_event', 'model', 'canonical'])
def test_unknown_oauth_values_never_reach_public_surfaces(browser_world, envelope, surface):
    world, redactor = browser_world
    assert not redactor.contains(CODE) and not redactor.contains(STATE)
    assert redactor.contains(KNOWN)
    row, events, messages, canonical = _run(world, envelope=envelope)
    visible = _surfaces(row, events, messages, canonical)[surface]
    assert CODE not in visible
    assert STATE not in visible
    assert 'T 示例' in visible


def test_original_url_is_checked_for_the_correct_owner_and_denied_rows_are_not_seeded(browser_world, monkeypatch):
    world, _ = browser_world
    import lib.browser.access as access
    from lib.browser._resolve import current_work_tab
    seen = []
    actual = access.is_read_allowed
    def check(owner, url):
        seen.append((owner, url))
        return actual(owner, url)
    monkeypatch.setattr(access, 'is_read_allowed', check)
    denied = 'https://denied.example/private?code=SYNTHETIC_DENIED'
    world['tabs'][0]['automation'] = True
    world['tabs'].insert(0, {'id': 6, 'title': 'DENIED TITLE', 'url': denied,
                             'automation': True})
    row, events, messages, canonical = _run(world)
    result = _surfaces(row, events, messages, canonical)
    assert any(str(owner) == OWNER and url == URL for owner, url in seen)
    assert any(str(owner) == OWNER and url == denied for owner, url in seen)
    assert all('DENIED TITLE' not in text and 'SYNTHETIC_DENIED' not in text
               for text in result.values())
    assert current_work_tab((OWNER, DEVICE)) == 7
    assert all(call[2] == {'owner_user_id': OWNER, 'client_id': DEVICE}
               for call in world['calls'])


def test_unowned_device_never_reaches_fake_browser(browser_world):
    world, _ = browser_world
    row, events, messages, canonical = _run(world, device='foreign-device')
    assert not world['calls']
    assert 'browser_client_disconnected' in canonical.text()


@pytest.mark.parametrize('new_tab', [False, True])
def test_navigation_uses_original_url_and_reports_only_safe_display(browser_world, new_tab):
    world, _ = browser_world
    args = {'url': URL, 'new_tab': new_tab, 'wait_for_load': False}
    if not new_tab:
        args['tab_id'] = 7
    row, events, messages, canonical = _run(world, 'browser_navigate', args)
    call = next(call for call in world['calls'] if call[0] in ('navigate', 'create_tab'))
    assert call[1]['url'] == URL and call[1]['waitForLoad'] is False
    if not new_tab:
        assert call[1]['tabId'] == 7
    visible = _surfaces(row, events, messages, canonical)
    # The handler owns result metadata; the separately-owned label/query is
    # not covered by this handler fix and still needs its own repair.
    early_results = next(e['results'] for e in events if e.get('type') == 'tool_result')
    for text in (json.dumps(early_results, ensure_ascii=False), visible['model'], visible['canonical']):
        assert CODE not in text and STATE not in text
        assert 'page=2' in text


@pytest.mark.parametrize(('url', 'secrets'), [
    ('https://a.test/cb?code=ONE&state=TWO&code=THREE&page=2', ('ONE', 'TWO', 'THREE')),
    ('https://a.test/cb?%63%6F%64%65=ONE&StaTe=TWO', ('ONE', 'TWO')),
    ('https://a.test/cb?%2563ode=ONE', ('ONE',)),
    ('https://a.test/cb?ok=1&amp;code=ONE', ('ONE',)),
    ('https://a.test/cb?next=https%3A%2F%2Fa.test%2F%3Fcode%3DONE', ('ONE',)),
    ('https://a.test/cb?next=https%3A%2F%2Fa.test%2F%23OPAQUE', ('OPAQUE',)),
    ('https://a.test/cb?token=ONE&auth_key=TWO', ('ONE', 'TWO')),
    ('https://a.test/cb?X-Amz-Signature=ONE&X-Amz-Credential=TWO', ('ONE', 'TWO')),
    ('https://a.test/cb?X-Goog-Signature=ONE&q-signature=TWO&upsig=THREE', ('ONE', 'TWO', 'THREE')),
    ('https://user-name:user-pass@a.test/cb?q=hello', ('user-name', 'user-pass')),
    ('https://user-name%3Auser-pass%40a.test/cb', ('user-name', 'user-pass')),
    ('user-name:user-pass@a.test', ('user-name', 'user-pass')),
    ('https://a.test/cb#access_token=ONE&state=TWO', ('ONE', 'TWO')),
    ('https://a.test/cb#token%3DONE', ('ONE',)),
    ('https://user-name:user-pass@[broken?code=ONE', ('user-name', 'user-pass', 'ONE')),
    ('https://a.test/cb?co%ZZde=ONE', ('ONE',)),
    ('https://a.test/cb?code=ONE\n&x=2', ('ONE',)),
])
def test_shared_url_display_hides_known_sensitive_shapes(url, secrets):
    from lib.browser.network_evidence import redact_url
    result = redact_url(url)
    for secret in secrets:
        assert secret not in result


@pytest.mark.parametrize('url', [
    'https://a.test/search?q=hello+world&page=2',
    'https://a.test/search?q=C%23&page=2',
    'https://a.test/search?q=hello%2520world&page=2',
    'https://a.test/search?%2566ilter=on&page=2',
    'https://a.test/search?q=%E4%BD%A0%E5%A5%BD&x=a%2Fb&x=&page=02',
    'https://例子.测试/路径?q=咖啡&page=1',
    'https://a.test/?design=modern&assign=1',
    'about:blank',
    'webpack:///src/main.js',
])
def test_shared_url_display_keeps_ordinary_url_bytes(url):
    from lib.browser.network_evidence import redact_url
    assert redact_url(url) == url


def test_list_filter_and_tab_id_work_without_replacing_original_url(browser_world):
    world, _ = browser_world
    row, events, messages, canonical = _run(world)
    outputs = _surfaces(row, events, messages, canonical)
    assert 'Tab 7: T 示例' in outputs['model']
    assert 'page=2' in outputs['model']
    assert world['tabs'][0]['url'] == URL
    row, events, messages, canonical = _run(world, 'browser_navigate', {
        'tab_id': 7, 'url': 'https://a.test/next?q=天气&page=2'})
    navigation = next(call for call in world['calls'] if call[0] == 'navigate')
    assert navigation[1]['tabId'] == 7
    assert navigation[1]['url'] == 'https://a.test/next?q=天气&page=2'


def test_denied_navigation_does_not_issue_a_command(browser_world):
    world, _ = browser_world
    row, events, messages, canonical = _run(world, 'browser_navigate', {
        'tab_id': 7, 'url': 'https://denied.example/?page=2'})
    assert not any(call[0] in ('navigate', 'create_tab') for call in world['calls'])
    assert 'browser_access_denied' in canonical.text()


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
def test_known_credential_in_a_sensitive_url_field_is_hidden_before_event(browser_world, envelope):
    world, redactor = browser_world
    assert redactor.contains(KNOWN)
    world['tabs'][0]['url'] = f'https://a.test/?code={KNOWN}&page=2'
    row, events, messages, canonical = _run(world, envelope=envelope)
    assert all(KNOWN not in text for text in _surfaces(row, events, messages, canonical).values())


def test_network_receipt_and_inventory_share_safe_url_without_reauthorizing_it(monkeypatch):
    from lib.browser.content import collect_content_and_network
    from lib.browser.network_evidence import redact_url
    seen = []
    def allowed(owner, url):
        seen.append((owner, url))
        return True
    monkeypatch.setattr('lib.browser.access.is_read_allowed', allowed)
    endpoint = ('https://a.test/api/search?query=coffee&page=1'
                '&X-Amz-Signature=SIGNED_SYNTHETIC')
    payload = {'url': 'https://a.test/search', 'text': 'Search', 'network': {
        'responses': [{'url': endpoint, 'status': 200, 'contentType': 'application/json',
                       'responsePreview': json.dumps({'items': [{
                           'title': 'coffee guide', 'description': 'useful details'}]})}]}}
    receipt, inventory = collect_content_and_network(
        payload, owner_user_id=OWNER,
        target={'kind': 'list', 'query': 'coffee'}, max_entries=12)
    assert (OWNER, endpoint) in seen
    assert inventory['candidate_count'] == 1
    candidate = inventory['candidates'][0]['url']
    assert candidate == redact_url(endpoint)
    assert candidate in [item['url'] for item in receipt['evidence']]
    assert 'SIGNED_SYNTHETIC' not in json.dumps([receipt, inventory])
    assert 'query=coffee&page=1' in candidate
    assert (OWNER, candidate) not in seen


def test_legacy_element_fallback_redacts_only_display_url():
    from lib.browser.handlers._tabs import _render_read_result
    source = {'url': URL, 'title': 'T 示例', 'elements': [{'tag': 'a', 'text': 'continue'}]}
    rendered = _render_read_result(source, 7)
    assert CODE not in rendered and STATE not in rendered
    assert 'page=2' in rendered and 'T 示例' in rendered and 'continue' in rendered
    assert source['url'] == URL


def test_click_still_detects_a_raw_url_change_even_when_only_credentials_differ(browser_world):
    """Behavior witness only: the separate action-receipt display is not fixed here."""
    world, _ = browser_world
    world['tabs'][0]['url'] = 'https://a.test/?code=BEFORE_SYNTHETIC'
    world['next_url'] = 'https://a.test/?code=AFTER_SYNTHETIC'
    row, events, messages, canonical = _run(world, 'browser_click', {
        'tab_id': 7, 'selector': '#continue'})
    assert 'page navigated' in canonical.text()
    click = next(call for call in world['calls'] if call[0] == 'click_element')
    assert click[1]['tabId'] == 7 and click[1]['selector'] == '#continue'
    assert all(call[2] == {'owner_user_id': OWNER, 'client_id': DEVICE}
               for call in world['calls'])


def test_navigation_domain_policy_receives_the_original_input_url(browser_world, monkeypatch):
    world, _ = browser_world
    import lib.browser.access as access
    seen = []
    real_normalize = access.normalize_domain
    def record(value):
        seen.append(value)
        return real_normalize(value)
    monkeypatch.setattr(access, 'normalize_domain', record)
    _run(world, 'browser_navigate', {'url': URL, 'tab_id': 7})
    assert URL in seen
    assert next(call for call in world['calls'] if call[0] == 'navigate')[1]['url'] == URL


def test_url_used_as_a_tab_title_is_redacted_at_both_positions(browser_world):
    world, _ = browser_world
    world['tabs'][0]['title'] = URL
    row, events, messages, canonical = _run(world)
    for text in _surfaces(row, events, messages, canonical).values():
        assert CODE not in text and STATE not in text
    assert 'Tab 7: https://a.test/' in canonical.text()


def test_invalid_tab_list_withholds_untrusted_payload(browser_world):
    world, _ = browser_world
    world['raw_tabs'] = {'url': URL, 'other': 'SYNTHETIC_INVALID_REPLY'}
    row, events, messages, canonical = _run(world)
    for text in _surfaces(row, events, messages, canonical).values():
        assert CODE not in text and STATE not in text
        assert 'SYNTHETIC_INVALID_REPLY' not in text
    assert 'browser_list_tabs_invalid_result' in canonical.text()


def test_known_value_under_ordinary_query_key_is_covered_by_later_settlement(browser_world):
    """Known-value settlement differs from the earlier handler event boundary."""
    world, redactor = browser_world
    world['tabs'][0]['url'] = f'https://a.test/?q={KNOWN}'
    assert redactor.contains(KNOWN)
    row, events, messages, canonical = _run(world)
    surfaces = _surfaces(row, events, messages, canonical)
    assert KNOWN not in surfaces['model'] and KNOWN not in surfaces['canonical']
