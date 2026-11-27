"""Browser presentation regressions through registered dispatch, offline only.

Fixtures carry only synthetic secrets and an in-memory browser. The shared
fixture blocks network and substitutes a synthetic known-credential authority.
"""
from __future__ import annotations

import json

import pytest

from tests.browser.test_browser_url_display_security import (
    CODE, DEVICE, KNOWN, OWNER, STATE, URL, _run, _surfaces, browser_world,
)

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
@pytest.mark.parametrize('case', [
    'tab_title', 'known_query', 'action_receipt', 'navigation_label',
    'read_elements', 'read_canonical', 'history', 'list_error',
    'navigation_error', 'navigation_non_object',
])
def test_browser_sensitive_displays_are_safe_before_every_result_boundary(
        browser_world, case, envelope):
    world, redactor = browser_world
    title = f'Login {URL} — 示例'
    secrets = [CODE, STATE]
    name, args = 'browser_list_tabs', {}
    if case == 'tab_title':
        world['tabs'][0]['url'] = 'https://a.test/read?page=2'
        world['tabs'][0]['title'] = title
    elif case == 'known_query':
        world['tabs'][0]['url'] = f'https://a.test/?q={KNOWN}&page=2'
        secrets = [KNOWN]
        assert redactor.contains(KNOWN)
    elif case == 'action_receipt':
        world['tabs'][0]['url'] = 'https://a.test/?code=PREVIOUS_SYNTHETIC'
        world['next_url'] = URL
        name, args = 'browser_click', {'tab_id': 7, 'selector': '#continue'}
    elif case == 'navigation_label':
        name, args = 'browser_navigate', {'tab_id': 7, 'url': URL}
    elif case == 'read_elements':
        name, args = 'browser_read_page', {'tab_id': 7, 'mode': 'elements'}
        world['script']['get_interactive_elements'] = ({
            'url': URL, 'title': title, 'elements': [
                {'tag': 'a', 'href': URL, 'text': 'continue', 'selector': '#a'}]}, None)
    elif case == 'read_canonical':
        name, args = 'browser_read_page', {'tab_id': 7, 'mode': 'auto'}
        world['script']['read_tab'] = ({
            'url': 'https://a.test/read?page=2', 'title': title,
            'text': 'A normal readable article with sufficient ordinary content.'}, None)
    elif case == 'history':
        name = 'browser_get_history'
        world['script']['get_history'] = ([{'title': title, 'url': URL,
                                            'visitCount': 1}], None)
    elif case == 'list_error':
        world['script']['list_tabs'] = (None, f'bridge failure {URL}')
    elif case == 'navigation_error':
        name, args = 'browser_navigate', {'tab_id': 7, 'url': URL}
        world['script']['navigate'] = (None, f'bridge failure {URL}')
    elif case == 'navigation_non_object':
        name, args = 'browser_navigate', {'tab_id': 7, 'url': URL}
        world['script']['navigate'] = (f'unexpected reply {URL}', None)
    row, events, messages, canonical = _run(world, name, args, envelope=envelope)
    surfaces = _surfaces(row, events, messages, canonical)
    surfaces['start_label'] = str(world['start_event']['query'])
    leaks = {where: [s for s in secrets if s in text]
             for where, text in surfaces.items() if any(s in text for s in secrets)}
    assert leaks == {}
    if case == 'action_receipt':
        assert 'page navigated' in surfaces['canonical']
        assert any(cmd == 'click_element' and params['tabId'] == 7
                   for cmd, params, _ in world['calls'])
    if case in ('navigation_label', 'navigation_error', 'navigation_non_object'):
        sent = [params for cmd, params, _ in world['calls'] if cmd == 'navigate']
        assert sent and sent[0]['url'] == URL and sent[0]['tabId'] == 7


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
def test_action_denied_destination_does_not_disclose_title_or_url(browser_world, envelope):
    world, _ = browser_world
    world['tabs'][0]['url'] = 'https://a.test/home'
    world['next_url'] = 'https://denied.example/private?code=DENIED_SYNTHETIC'
    world['tabs'][0]['title'] = 'Ordinary title'
    def click(params):
        world['tabs'][0] = {'id': 7, 'title': 'DENIED TITLE', 'url': world['next_url']}
        return {'clicked': True, 'tag': 'button', 'text': 'Continue'}, None
    world['script']['click_element'] = click
    row, events, messages, canonical = _run(
        world, 'browser_click', {'tab_id': 7, 'selector': '#go'}, envelope=envelope)
    for value in _surfaces(row, events, messages, canonical).values():
        assert 'DENIED TITLE' not in value and 'denied.example' not in value
        assert 'DENIED_SYNTHETIC' not in value


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
def test_owner_scoped_known_credential_set_is_not_reused_across_owners(
        browser_world, monkeypatch, envelope):
    from lib.tool_results.credential_redaction import KnownCredentialRedactor
    world, _ = browser_world
    other_owner, other_device = '4199', 'synthetic-browser-two'
    first, second = 'OWNER_ONE_SYNTHETIC', 'OWNER_TWO_SYNTHETIC'
    by_owner = {
        int(OWNER): KnownCredentialRedactor.build([('owner-one', first)]),
        int(other_owner): KnownCredentialRedactor.build([('owner-two', second)]),
    }
    seen = []
    def redactor(*, owner_user_id=None):
        seen.append(owner_user_id)
        assert owner_user_id in by_owner
        return by_owner[owner_user_id]
    monkeypatch.setattr(
        'lib.tool_results.credential_redaction.known_credential_redactor', redactor)
    world['tabs'][0]['url'] = f'https://a.test/?q={first}&page=1'
    row, events, messages, canonical = _run(world, envelope=envelope)
    assert all(first not in text for text in _surfaces(row, events, messages, canonical).values())
    world.update(owner=other_owner, device=other_device)
    world['tabs'][0]['url'] = f'https://a.test/?q={second}&page=2'
    row, events, messages, canonical = _run(
        world, envelope=envelope, owner=other_owner, device=other_device)
    assert all(second not in text for text in _surfaces(row, events, messages, canonical).values())
    assert int(OWNER) in seen and int(other_owner) in seen


@pytest.mark.parametrize(('title', 'secret'), [
    ('Go to https://user-one:pass-one@a.test/path?q=ok', 'pass-one'),
    ('Go to https://a.test/path#access_token=FRAGMENT_SYNTHETIC', 'FRAGMENT_SYNTHETIC'),
    ('Go to https://a.test/?%2563ode=ENCODED_SYNTHETIC', 'ENCODED_SYNTHETIC'),
    ('Go to https://a.test/?X-Amz-Signature=SIGNATURE_SYNTHETIC', 'SIGNATURE_SYNTHETIC'),
    ('Go to https://a.test/?co%ZZde=BROKEN_SYNTHETIC', 'BROKEN_SYNTHETIC'),
])
def test_url_bearing_title_shapes_are_hidden(browser_world, title, secret):
    world, _ = browser_world
    world['tabs'][0] = {'id': 7, 'title': title,
                        'url': 'https://a.test/read?q=普通&page=2'}
    row, events, messages, canonical = _run(world)
    for text in _surfaces(row, events, messages, canonical).values():
        assert secret not in text
    assert 'q=普通&page=2' in canonical.text()


@pytest.mark.parametrize(('cached_url', 'cached_title', 'visible'), [
    ('https://denied.example/private?code=DENIED_SYNTHETIC', 'DENIED CACHED TITLE', False),
    ('https://a.test/ordinary?page=2', 'Allowed ordinary title', True),
])
def test_cached_title_label_rechecks_current_owner_domain_policy(
        browser_world, monkeypatch, cached_url, cached_title, visible):
    import time
    from lib.browser import tab_titles
    world, _ = browser_world
    monkeypatch.setattr(tab_titles, '_tabs', {
        (OWNER, DEVICE): {7: (cached_title, cached_url, time.time())}})
    row, events, messages, canonical = _run(world, 'browser_navigate', {
        'tab_id': 7, 'url': 'https://a.test/ordinary?page=2'})
    shown = str(world['start_event']['query'])
    if visible:
        assert cached_title in shown
    else:
        assert cached_title not in shown and 'DENIED_SYNTHETIC' not in shown


@pytest.mark.parametrize('bad_row', [
    'MALFORMED_SYNTHETIC',
    {'title': f'bad {URL}', 'url': URL},
    {'id': 7, 'title': {'url': URL}, 'url': 'https://a.test/'},
    {'id': 7, 'title': 'safe', 'url': {'url': URL}},
])
def test_malformed_tab_rows_fail_closed_without_fabricating_an_empty_list(browser_world, bad_row):
    world, _ = browser_world
    world['raw_tabs'] = [bad_row]
    row, events, messages, canonical = _run(world)
    visible = _surfaces(row, events, messages, canonical)
    assert 'browser_list_tabs_invalid_result' in canonical.text()
    assert 'Open tabs (0 total)' not in canonical.text()
    for text in visible.values():
        assert 'MALFORMED_SYNTHETIC' not in text and CODE not in text and STATE not in text


def test_unclassified_list_bridge_error_is_not_reflected(browser_world):
    world, _ = browser_world
    world['script']['list_tabs'] = (None, 'OPAQUE_UNCLASSIFIED_SYNTHETIC')
    row, events, messages, canonical = _run(world)
    assert 'browser_list_tabs_failed' in canonical.text()
    assert all('OPAQUE_UNCLASSIFIED_SYNTHETIC' not in text
               for text in _surfaces(row, events, messages, canonical).values())


@pytest.mark.parametrize('value', [{'url': URL}, ['https://a.test/?code=DICT_SYNTHETIC']])
def test_non_string_url_display_is_never_reflected(value):
    from lib.browser.network_evidence import redact_url
    shown = redact_url(value)
    assert shown == '[URL withheld]'


def test_known_value_is_redacted_in_independent_canonical_even_when_projection_is_clean(
        browser_world, monkeypatch):
    import lib.browser.content as content
    world, _ = browser_world
    receipt = content.EvidenceReceipt({
        'status': 'ok', 'title': 'Ordinary title', 'url': 'https://a.test/page',
        'content': 'Ordinary visible article text.', 'records': [], 'evidence': [],
        'coverage': {'scope': 'observed_page', 'truncated': False,
                     'stop_reason': 'observed_content', 'missing_fields': [],
                     'media_unread': False}})
    receipt.evidence_json = json.dumps({
        'url': f'https://a.test/?q={KNOWN}',
        'encoded': 'https://a.test/?code=HIDDEN_UNKNOWN_SYNTHETIC',
    })
    monkeypatch.setattr(content, 'collect_content', lambda *a, **kw: receipt)
    world['script']['read_tab'] = ({'url': 'https://a.test/page',
                                    'text': 'Ordinary visible article text.'}, None)
    row, events, messages, canonical = _run(world, 'browser_read_page',
                                           {'tab_id': 7, 'mode': 'text'})
    visible = _surfaces(row, events, messages, canonical)
    assert 'Ordinary title' in visible['model']
    assert KNOWN not in visible['canonical']
    assert 'HIDDEN_UNKNOWN_SYNTHETIC' not in visible['canonical']
    assert json.loads(visible['canonical'])['url'].startswith('https://a.test/?q=')


def test_title_projection_occurs_before_label_clipping(browser_world, monkeypatch):
    import time
    from lib.browser import tab_titles
    world, _ = browser_world
    title = 'A' * 53 + KNOWN
    monkeypatch.setattr(tab_titles, '_tabs', {
        (OWNER, DEVICE): {7: (title, 'https://a.test/ordinary', time.time())}})
    _run(world, 'browser_navigate', {'url': 'https://a.test/', 'tab_id': 7})
    shown = str(world['start_event']['query'])
    assert KNOWN[:8] not in shown


def test_cached_title_owner_device_ambiguity_revocation_and_raw_policy(browser_world, monkeypatch):
    import time
    import lib.browser.access as access
    from lib.browser import tab_titles
    world, _ = browser_world
    now = time.time()
    other_owner, other_device = '4199', 'synthetic-browser-two'
    raw = 'https://a.test/?code=OWNER_CHECK_SYNTHETIC'
    monkeypatch.setattr(tab_titles, '_tabs', {
        (OWNER, DEVICE): {7: ('Owner one', raw, now)},
        (OWNER, other_device): {7: ('Device two', 'https://a.test/two', now)},
        (other_owner, DEVICE): {7: ('Owner two', 'https://a.test/two', now)},
    })
    seen, denied = [], set()
    def policy(owner, url):
        seen.append((str(owner), url))
        return (str(owner), url) not in denied
    monkeypatch.setattr(access, 'is_read_allowed', policy)
    assert tab_titles.tab_title(OWNER, 7, client_ids=[DEVICE]) == 'Owner one'
    assert (OWNER, raw) in seen
    assert tab_titles.tab_title(other_owner, 7, client_ids=[DEVICE]) == 'Owner two'
    assert tab_titles.tab_title(OWNER, 7, client_ids=[DEVICE, other_device]) == ''
    denied.add((OWNER, raw))
    assert tab_titles.tab_title(OWNER, 7, client_ids=[DEVICE]) == ''
    assert tab_titles.tab_title(other_owner, 7, client_ids=[DEVICE]) == 'Owner two'
    assert tab_titles.tab_title('', 7, client_ids=[DEVICE]) == ''


@pytest.mark.parametrize('bad_url', [
    '', None, 'https://a.test/%ZZ', 'https://[broken', 'javascript:alert(1)',
    'https://a.test/\npath', 'https:///missing-host', 'https://user%40host/',
    'https://host with space/', 'https://host\\@a.test/',
])
def test_cached_title_with_missing_or_unparseable_original_url_is_withheld(
        browser_world, monkeypatch, bad_url):
    import time
    from lib.browser import tab_titles
    monkeypatch.setattr(tab_titles, '_tabs', {
        (OWNER, DEVICE): {7: ('Unverified title', bad_url, time.time())}})
    assert tab_titles.tab_title(OWNER, 7, client_ids=[DEVICE]) == ''


def test_element_relative_url_and_known_value_are_projected_before_clipping(browser_world):
    world, _ = browser_world
    world['script']['get_interactive_elements'] = ({
        'url': 'https://a.test/view', 'title': 'Normal title',
        'elements': [{'tag': 'a', 'href': '/callback?code=RELATIVE_SYNTHETIC',
                      'text': 'A' * 55 + KNOWN, 'selector': '#go'}]}, None)
    row, events, messages, canonical = _run(world, 'browser_read_page',
                                           {'tab_id': 7, 'mode': 'elements'})
    for text in _surfaces(row, events, messages, canonical).values():
        assert 'RELATIVE_SYNTHETIC' not in text
        assert KNOWN[:5] not in text


def test_sparse_summary_relative_links_and_form_actions_are_not_raw(browser_world):
    world, _ = browser_world
    world['script']['read_tab'] = ({'url': 'https://a.test/view', 'text': ''}, None)
    world['script']['execute_js'] = ({'__error': True}, None)
    world['script']['summarize_page'] = ({
        'url': 'https://a.test/view', 'title': 'Ordinary title',
        'mainButtons': [{'text': 'B' * 45 + KNOWN, 'selector': '#b'}],
        'mainLinks': [{'text': 'Next', 'href': '/next?code=LINK_SYNTHETIC'}],
        'forms': [{'method': 'GET', 'action': '/submit?state=FORM_SYNTHETIC'}]}, None)
    row, events, messages, canonical = _run(world, 'browser_read_page',
                                           {'tab_id': 7, 'mode': 'auto'})
    for text in _surfaces(row, events, messages, canonical).values():
        assert 'LINK_SYNTHETIC' not in text and 'FORM_SYNTHETIC' not in text
        assert KNOWN[:5] not in text


def test_execute_js_tab_title_is_projected_before_utf16_clipping(browser_world, monkeypatch):
    import time
    from lib.browser import tab_titles
    world, _ = browser_world
    title = 'A' * 234 + KNOWN
    monkeypatch.setattr(tab_titles, '_tabs', {
        (OWNER, DEVICE): {7: (title, 'https://a.test/ordinary', time.time())}})
    world['script']['execute_js'] = ({'value': 'ordinary result'}, None)
    row, events, messages, canonical = _run(world, 'browser_execute_js',
                                           {'tab_id': 7, 'code': '1'})
    for text in _surfaces(row, events, messages, canonical).values():
        assert KNOWN[:5] not in text


def test_unmatched_action_candidate_is_projected_before_clipping(browser_world):
    world, _ = browser_world
    world['script']['get_interactive_elements'] = ({
        'elements': [{'tag': 'a', 'text': 'A' * 56 + KNOWN,
                      'selector': '#candidate'}]}, None)
    row, events, messages, canonical = _run(world, 'browser_click', {
        'tab_id': 7, 'text': 'target-not-present'})
    for text in _surfaces(row, events, messages, canonical).values():
        assert KNOWN[:4] not in text


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
def test_operator_ban_rejects_raw_url_without_reflecting_credentials(
        browser_world, monkeypatch, envelope):
    from lib.search import url_access
    world, _ = browser_world
    # Restore the real refusal producer, while injecting only synthetic rules.
    monkeypatch.setattr(url_access, 'blocked_url_message', world['blocked_url_message'])
    monkeypatch.setattr(url_access, '_entries', lambda: ['denied.example/private'])
    raw = ('https://USER_SYNTHETIC:PASS_SYNTHETIC@denied.example/private'
           f'?code={CODE}&state={STATE}&q={KNOWN}#FRAGMENT_SYNTHETIC')
    row, events, messages, canonical = _run(
        world, 'browser_navigate', {'tab_id': 7, 'url': raw}, envelope=envelope)
    surfaces = _surfaces(row, events, messages, canonical)
    surfaces['start_label'] = str(world['start_event']['query'])
    for value in surfaces.values():
        for secret in ('USER_SYNTHETIC', 'PASS_SYNTHETIC', CODE, STATE, KNOWN,
                       'FRAGMENT_SYNTHETIC'):
            assert secret not in value
    assert 'denied.example/private' in canonical.text()
    assert 'skip_domains' in canonical.text()
    assert not any(cmd in ('navigate', 'create_tab') for cmd, _params, _route in world['calls'])


@pytest.mark.parametrize(('title', 'secret'), [
    (r'Open https:\/\/a.test\/?code=ESCAPED_SYNTHETIC', 'ESCAPED_SYNTHETIC'),
    ('Open https%3A%2F%2Fa.test%2F%3Fstate%3DPERCENT_SYNTHETIC', 'PERCENT_SYNTHETIC'),
    ('Open https%253A%252F%252Fa.test%252F%253Fcode%253DDEEP_SYNTHETIC', 'DEEP_SYNTHETIC'),
    ('Open https&#58;&#47;&#47;a.test/?code=HTML_SYNTHETIC', 'HTML_SYNTHETIC'),
])
def test_escaped_or_encoded_title_url_does_not_echo_credentials(browser_world, title, secret):
    world, _ = browser_world
    world['tabs'][0]['title'] = title
    world['tabs'][0]['url'] = 'https://a.test/ordinary?q=天气&page=2'
    row, events, messages, canonical = _run(world)
    for value in _surfaces(row, events, messages, canonical).values():
        assert secret not in value
    assert 'q=天气&page=2' in canonical.text()


def test_title_cache_denies_on_policy_error_and_live_revocation_in_labels(browser_world, monkeypatch):
    import time
    import lib.browser.access as access
    from lib.browser import tab_titles
    world, _ = browser_world
    raw = 'https://a.test/private?code=POLICY_SYNTHETIC'
    monkeypatch.setattr(tab_titles, '_tabs', {
        (OWNER, DEVICE): {7: ('Previously allowed title', raw, time.time())}})
    real = access.is_read_allowed
    state = {'denied': False, 'error': False}
    def checked(owner, url):
        if url == raw:
            if state['error']:
                raise RuntimeError('synthetic policy unavailable')
            return not state['denied']
        return real(owner, url)
    monkeypatch.setattr(access, 'is_read_allowed', checked)
    def label():
        _run(world, 'browser_navigate', {'tab_id': 7, 'url': 'https://a.test/public'})
        return str(world['start_event']['query'])
    assert 'Previously allowed title' in label()
    state['denied'] = True
    assert 'Previously allowed title' not in label()
    state.update(denied=False, error=True)
    assert 'Previously allowed title' not in label()


def test_content_title_is_projected_before_content_budget_clipping(browser_world):
    world, _ = browser_world
    world['script']['read_tab'] = ({
        'url': 'https://a.test/ordinary',
        'title': 'A' * 507 + KNOWN,
        'text': 'A normal article with sufficient ordinary readable content.'}, None)
    row, events, messages, canonical = _run(world, 'browser_read_page',
                                           {'tab_id': 7, 'mode': 'text'})
    for text in _surfaces(row, events, messages, canonical).values():
        assert KNOWN[:5] not in text


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
def test_real_known_redactor_factory_preserves_task_tenant_and_integer_owner(
        browser_world, monkeypatch, envelope, tmp_path):
    from lib.identity import PrincipalContext
    from lib.model_routing import OwnerBoundary, request_authority
    from lib.tool_results import credential_redaction as redaction
    world, _ = browser_world
    monkeypatch.setattr(redaction, 'known_credential_redactor', world['original_redactor_factory'])
    monkeypatch.setattr(redaction, '_source_identity', lambda owner: ('synthetic', owner))
    monkeypatch.setattr(redaction, '_server_config_path', lambda: str(tmp_path / 'empty-config'))
    monkeypatch.setattr(redaction, '_server_config_values', lambda path: [])
    monkeypatch.setattr(redaction, '_vault_values', lambda: [])
    repository = object()
    secrets = {'tenant-a': 'TENANT_A_SYNTHETIC_SECRET',
               'tenant-b': 'TENANT_B_SYNTHETIC_SECRET'}
    seen = []
    def model_values(boundary, *, repository=None):
        seen.append((boundary.owner_user_id, boundary.tenant_id, repository))
        return [('tenant', secrets[boundary.tenant_id])]
    monkeypatch.setattr(redaction, '_model_routing_values', model_values)
    for tenant, secret in secrets.items():
        world['tabs'][0]['url'] = f'https://a.test/?q={secret}&page=2'
        task_scope = {'_tenant_id': tenant, '_principalContext': PrincipalContext.user(
            subject_id=f'user:{OWNER}', owner_user_id=int(OWNER), tenant_id=tenant).to_payload()}
        request_authority.bind_request_routing_authority(
            task_scope, repository, OwnerBoundary.create(int(OWNER), tenant))
        with redaction.credential_redaction_scope(
                task=task_scope, owner_user_id=int(OWNER)):
            row, events, messages, canonical = _run(
                world, envelope=envelope, task_extra=task_scope)
        for text in _surfaces(row, events, messages, canonical).values():
            assert secret not in text
        assert (int(OWNER), tenant, repository) in seen
        # Also prove a pre-hook can bind the task tenant without relying on an
        # ambient worker context, while still rejecting the original URL.
        from lib.search import url_access
        with monkeypatch.context() as local:
            local.setattr(url_access, '_entries', lambda: ['denied.example'])
            local.setattr(url_access, 'blocked_url_message', world['blocked_url_message'])
            raw = f'https://denied.example/path?q={secret}'
            row, events, messages, canonical = _run(
                world, 'browser_navigate', {'url': raw, 'tab_id': 7},
                envelope=envelope, task_extra=task_scope)
        for text in _surfaces(row, events, messages, canonical).values():
            assert secret not in text
        assert 'skip_domains' in canonical.text()


def test_unbound_label_does_not_echo_unverified_query():
    from lib.browser.display import browser_tool_display
    label = browser_tool_display('browser_navigate', {
        'url': f'https://a.test/path?q={KNOWN}'})
    assert KNOWN not in label and 'https://a.test/path' in label


def test_credential_scope_restores_after_reuse_exception_cancel_and_parallel_owners(
        browser_world, monkeypatch, tmp_path):
    """Exercise real scope/factory on reusable threads, with synthetic sources."""
    from concurrent.futures import ThreadPoolExecutor
    import threading
    from lib.identity import PrincipalContext
    from lib.llm.llm_errors import AbortedError
    from lib.model_routing import OwnerBoundary, request_authority
    from lib.tasks_pkg.handlers import browser as browser_handler
    from lib.tool_results import credential_redaction as redaction

    world, _ = browser_world
    monkeypatch.setattr(redaction, 'known_credential_redactor', world['original_redactor_factory'])
    monkeypatch.setattr(redaction, '_source_identity', lambda owner: ('synthetic', owner))
    monkeypatch.setattr(redaction, '_server_config_path', lambda: str(tmp_path / 'empty'))
    monkeypatch.setattr(redaction, '_server_config_values', lambda path: [])
    monkeypatch.setattr(redaction, '_vault_values', lambda: [])
    keys = {(owner, tenant): f'KEY_{owner}_{tenant}_SYNTHETIC'
            for owner in (4198, 4199) for tenant in ('tenant-a', 'tenant-b')}
    repos = {key: object() for key in keys}
    def source(boundary, *, repository=None):
        key = (boundary.owner_user_id, boundary.tenant_id)
        assert repository is repos[key]
        return [('scope', keys[key])]
    monkeypatch.setattr(redaction, '_model_routing_values', source)

    def make_task(owner, tenant):
        task = {'_userId': owner, '_tenant_id': tenant,
                '_principalContext': PrincipalContext.user(
                    subject_id=f'user:{owner}', owner_user_id=owner,
                    tenant_id=tenant).to_payload()}
        request_authority.bind_request_routing_authority(
            task, repos[(owner, tenant)], OwnerBoundary.create(owner, tenant))
        return task

    barrier = threading.Barrier(4)
    def fake_execute(_name, args, **kwargs):
        active = redaction._scope.get()
        expected = tuple(args['synthetic_boundary'])
        assert (active.boundary.owner_user_id, active.boundary.tenant_id) == expected
        assert active.repository is repos[expected]
        if args.get('parallel'):
            barrier.wait(timeout=5)
        if args.get('failure') == 'cancel':
            raise AbortedError('synthetic cancel')
        if args.get('failure') == 'error':
            raise RuntimeError('synthetic error')
        return f'Tab 7: https://a.test/?q={keys[expected]}'
    monkeypatch.setattr('lib.browser.dispatch.execute_browser_tool', fake_execute)
    monkeypatch.setattr(browser_handler, '_finalize_tool_round', lambda *args, **kw: None)

    def invoke(owner, tenant, *, failure='', parallel=False):
        expected = (owner, tenant)
        task = make_task(*expected)
        return browser_handler._handle_browser_tool(
            task, None, 'browser_list_tabs', 'call',
            {'synthetic_boundary': expected, 'failure': failure, 'parallel': parallel},
            1, {}, {}, None, False)[1]

    def nested_then_reuse():
        outer = make_task(4199, 'tenant-b')
        with redaction.credential_redaction_scope(task=outer, owner_user_id=4199):
            saved = redaction._scope.get()
            for failure, error in [('error', RuntimeError), ('cancel', AbortedError)]:
                with pytest.raises(error):
                    invoke(4198, 'tenant-a', failure=failure)
                assert redaction._scope.get() is saved
            value = invoke(4198, 'tenant-b')
            assert keys[(4198, 'tenant-b')] not in str(value)
            assert redaction._scope.get() is saved
        assert redaction._scope.get() is None

    with ThreadPoolExecutor(max_workers=1) as pool:
        pool.submit(nested_then_reuse).result()
        assert pool.submit(lambda: redaction._scope.get() is None).result()
        result = pool.submit(invoke, 4199, 'tenant-a').result()
        assert keys[(4199, 'tenant-a')] not in str(result)
        assert pool.submit(lambda: redaction._scope.get() is None).result()
    with ThreadPoolExecutor(max_workers=4) as pool:
        futures = [pool.submit(invoke, owner, tenant, parallel=True) for owner, tenant in keys]
        for key, future in zip(keys, futures):
            assert keys[key] not in str(future.result())


def test_invalid_principal_tenant_fails_before_dispatch_without_reflecting_args(
        browser_world, monkeypatch):
    from lib.identity import PrincipalContext
    from lib.tasks_pkg.handlers import browser as browser_handler
    world, _ = browser_world
    sent, events = [], []
    monkeypatch.setattr('lib.browser.dispatch.execute_browser_tool',
                        lambda *a, **kw: sent.append((a, kw)))
    monkeypatch.setattr(browser_handler, '_finalize_tool_round',
                        lambda *a, **kw: events.append((a, kw)))
    task = {'_userId': int(OWNER), '_tenant_id': 'tenant-b',
            '_principalContext': PrincipalContext.user(
                subject_id='synthetic', owner_user_id=int(OWNER),
                tenant_id='tenant-a').to_payload()}
    result = browser_handler._handle_browser_tool(
        task, None, 'browser_navigate', 'call', {'url': URL}, 1, {}, {}, None, False)
    assert not sent
    assert 'browser_presentation_unavailable' in str(result[1])
    assert CODE not in json.dumps(events, default=str)
    assert STATE not in json.dumps(events, default=str)


def test_mismatched_request_repository_and_unavailable_redactor_fail_closed(
        browser_world, monkeypatch):
    from lib.identity import PrincipalContext
    from lib.model_routing import OwnerBoundary, request_authority
    from lib.tasks_pkg.handlers import browser as browser_handler
    world, _ = browser_world
    sent, events = [], []
    monkeypatch.setattr('lib.browser.dispatch.execute_browser_tool',
                        lambda *a, **kw: sent.append((a, kw)))
    monkeypatch.setattr(browser_handler, '_finalize_tool_round',
                        lambda *a, **kw: events.append((a, kw)))
    def make_task():
        return {'_userId': int(OWNER), '_tenant_id': 'tenant-a',
                '_principalContext': PrincipalContext.user(
                    subject_id='synthetic', owner_user_id=int(OWNER),
                    tenant_id='tenant-a').to_payload()}
    wrong = make_task()
    request_authority.bind_request_routing_authority(
        wrong, object(), OwnerBoundary.create(int(OWNER), 'tenant-b'))
    result = browser_handler._handle_browser_tool(
        wrong, None, 'browser_navigate', 'call', {'url': URL}, 1, {}, {}, None, False)
    assert 'browser_presentation_unavailable' in str(result[1]) and not sent
    def unavailable(**kwargs):
        raise RuntimeError('EXCEPTION_SYNTHETIC_CREDENTIAL')
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor', unavailable)
    result = browser_handler._handle_browser_tool(
        make_task(), None, 'browser_navigate', 'call', {'url': URL}, 1, {}, {}, None, False)
    assert 'browser_presentation_unavailable' in str(result[1]) and not sent
    assert all(value not in json.dumps(events, default=str) for value in
               ('EXCEPTION_SYNTHETIC_CREDENTIAL', CODE, STATE))


@pytest.mark.parametrize(('raw', 'secret'), [
    ('https://denied.example/private?%2563ode=ENCODED_BAN_SYNTHETIC', 'ENCODED_BAN_SYNTHETIC'),
    ('https://denied.example/private?co%ZZde=MALFORMED_BAN_SYNTHETIC', 'MALFORMED_BAN_SYNTHETIC'),
    ('https://user:pass@denied.example/private#FRAGMENT_BAN_SYNTHETIC', 'FRAGMENT_BAN_SYNTHETIC'),
])
def test_operator_refusal_handles_encoded_and_malformed_urls_without_echo(
        browser_world, monkeypatch, raw, secret):
    from lib.search import url_access
    world, _ = browser_world
    monkeypatch.setattr(url_access, '_entries', lambda: ['denied.example/private'])
    refusal = world['blocked_url_message'](raw, owner_user_id=int(OWNER))
    assert refusal and 'skip_domains' in refusal and secret not in refusal
    assert 'user:pass@' not in refusal


def test_operator_refusal_keeps_ordinary_host_path_and_omits_query(browser_world, monkeypatch):
    from lib.search import url_access
    world, _ = browser_world
    monkeypatch.setattr(url_access, '_entries', lambda: ['denied.example/private'])
    refusal = world['blocked_url_message'](
        'https://denied.example/private?q=ordinary&page=2', owner_user_id=int(OWNER))
    assert 'denied.example/private' in refusal and 'skip_domains' in refusal
    assert 'q=ordinary' not in refusal and '[query withheld]' in refusal
    assert world['blocked_url_message']('https://a.test/allowed', owner_user_id=int(OWNER)) is None


def test_operator_ban_with_invalid_tenant_still_blocks_and_withholds_raw_args(
        browser_world, monkeypatch):
    from lib.identity import PrincipalContext
    from lib.search import url_access
    world, _ = browser_world
    monkeypatch.setattr(url_access, '_entries', lambda: ['denied.example'])
    extra = {'_tenant_id': 'tenant-b', '_principalContext': PrincipalContext.user(
        subject_id='synthetic', owner_user_id=int(OWNER), tenant_id='tenant-a').to_payload()}
    raw = f'https://denied.example/private?code={CODE}&q={KNOWN}'
    row, events, messages, canonical = _run(world, 'browser_navigate',
        {'url': raw, 'tab_id': 7}, task_extra=extra)
    for text in _surfaces(row, events, messages, canonical).values():
        assert CODE not in text and KNOWN not in text
    assert 'skip_domains' in canonical.text()
    assert not any(cmd in ('navigate', 'create_tab') for cmd, _, _ in world['calls'])


@pytest.mark.parametrize(('title', 'secret'), [
    ('Continue at /callback?code=RELATIVE_TITLE_SYNTHETIC', 'RELATIVE_TITLE_SYNTHETIC'),
    ('OAuth result ?state=STATE_TITLE_SYNTHETIC', 'STATE_TITLE_SYNTHETIC'),
    ('Return #access_token=FRAGMENT_TITLE_SYNTHETIC', 'FRAGMENT_TITLE_SYNTHETIC'),
])
def test_relative_url_bearing_title_does_not_echo_credential(browser_world, title, secret):
    world, _ = browser_world
    world['tabs'][0] = {'id': 7, 'title': title,
                        'url': 'https://a.test/ordinary?q=hello&page=2'}
    row, events, messages, canonical = _run(world)
    for value in _surfaces(row, events, messages, canonical).values():
        assert secret not in value
    assert 'q=hello&page=2' in canonical.text()


@pytest.mark.parametrize('form', ['raw', 'percent', 'plus'])
def test_known_unicode_and_escaped_value_is_redacted_before_any_projection(
        browser_world, monkeypatch, form):
    from urllib.parse import quote, quote_plus
    from lib.tool_results.credential_redaction import KnownCredentialRedactor
    world, _ = browser_world
    secret = '合成 secret+"UNIQUE"'
    known = KnownCredentialRedactor.build([('synthetic', secret)])
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor',
                        lambda **kwargs: known)
    value = {'raw': secret, 'percent': quote(secret, safe=''),
             'plus': quote_plus(secret)}[form]
    world['tabs'][0] = {'id': 7, 'title': f'普通标题 {secret}',
                        'url': f'https://a.test/?q={value}&page=2'}
    row, events, messages, canonical = _run(world)
    for text in _surfaces(row, events, messages, canonical).values():
        assert secret not in text and value not in text
    assert '普通标题' in canonical.text() and 'page=2' in canonical.text()


def test_ban_refusal_hides_partially_tokenized_known_query_value(browser_world, monkeypatch):
    from lib.search import url_access
    from lib.tool_results.credential_redaction import KnownCredentialRedactor
    world, _ = browser_world
    secret = 'PARTIAL_SYNTHETIC)REMAINDER'
    known = KnownCredentialRedactor.build([('synthetic', secret)])
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor',
                        lambda **kwargs: known)
    monkeypatch.setattr(url_access, '_entries', lambda: ['denied.example/private'])
    raw = f'https://denied.example/private?q={secret}&page=2'
    row, events, messages, canonical = _run(world, 'browser_navigate',
                                           {'tab_id': 7, 'url': raw})
    for text in _surfaces(row, events, messages, canonical).values():
        assert 'PARTIAL_SYNTHETIC' not in text and 'REMAINDER' not in text
    assert 'denied.example/private' in canonical.text() and 'skip_domains' in canonical.text()
    assert not world['calls']


def test_known_value_with_query_separator_is_redacted_before_url_shape_projection(
        browser_world, monkeypatch):
    from lib.tool_results.credential_redaction import KnownCredentialRedactor
    world, _ = browser_world
    secret = 'ALPHA_SYNTHETIC&segment=BETA_SYNTHETIC'
    known = KnownCredentialRedactor.build([('synthetic', secret)])
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor',
                        lambda **kwargs: known)
    world['tabs'][0] = {'id': 7, 'title': f'Login https://a.test/?code={secret}',
                        'url': f'https://a.test/?code={secret}&page=2'}
    row, events, messages, canonical = _run(world)
    for text in _surfaces(row, events, messages, canonical).values():
        assert 'ALPHA_SYNTHETIC' not in text and 'BETA_SYNTHETIC' not in text


def test_list_policy_failure_does_not_report_empty_or_reflect_error(browser_world, monkeypatch):
    import lib.browser.access as access
    world, _ = browser_world
    def unavailable(*args, **kwargs):
        raise RuntimeError(f'POLICY_ERROR_SYNTHETIC {URL}')
    monkeypatch.setattr(access, 'is_read_allowed', unavailable)
    row, events, messages, canonical = _run(world)
    assert 'browser_tab_policy_unavailable' in canonical.text()
    assert 'Open tabs (0 total)' not in canonical.text()
    for text in _surfaces(row, events, messages, canonical).values():
        assert 'POLICY_ERROR_SYNTHETIC' not in text and CODE not in text and STATE not in text


def test_invalid_tenant_fails_closed_through_registered_pipeline(browser_world):
    from lib.identity import PrincipalContext
    world, _ = browser_world
    extra = {'_tenant_id': 'tenant-b', '_principalContext': PrincipalContext.user(
        subject_id='synthetic', owner_user_id=int(OWNER), tenant_id='tenant-a').to_payload()}
    row, events, messages, canonical = _run(world, 'browser_navigate',
        {'url': URL, 'tab_id': 7}, task_extra=extra)
    assert not world['calls']
    assert 'browser_presentation_unavailable' in canonical.text()
    for text in _surfaces(row, events, messages, canonical).values():
        assert CODE not in text and STATE not in text
    assert CODE not in str(world['start_event']['query'])


def test_known_marker_with_spaces_and_brackets_cannot_split_fragment_projection(
        browser_world, monkeypatch):
    from lib.tool_results.credential_redaction import KnownCredentialRedactor
    world, _ = browser_world
    known = KnownCredentialRedactor.build([('label] with space', KNOWN)])
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor',
                        lambda **kwargs: known)
    world['tabs'][0] = {'id': 7, 'title': 'Ordinary title',
                        'url': f'https://a.test/?q={KNOWN}#FRAGMENT_AFTER_MARKER'}
    row, events, messages, canonical = _run(world)
    for text in _surfaces(row, events, messages, canonical).values():
        assert KNOWN not in text and 'FRAGMENT_AFTER_MARKER' not in text


@pytest.mark.parametrize('sensitive_source', [False, True])
def test_content_filter_never_receives_credential_url_or_raw_browser_text(
        browser_world, monkeypatch, sensitive_source):
    from lib.search import search_runtime
    from tofu_search.fetch import content_filter
    world, _ = browser_world
    observed = []
    def fake_filter(text, **kwargs):
        observed.append((text, kwargs))
        return text
    monkeypatch.setattr(search_runtime, 'ensure_search_runtime', lambda: None)
    monkeypatch.setattr(content_filter, 'filter_web_content', fake_filter)
    source = URL if sensitive_source else 'https://a.test/read?page=2'
    world['script']['read_tab'] = ({
        'url': source, 'title': 'Ordinary title',
        'elements': [{'tag': 'p', 'text': 'A' * 1600 + f' {URL}'}]}, None)
    row, events, messages, canonical = _run(world, 'browser_read_page',
                                           {'tab_id': 7, 'mode': 'text'})
    if sensitive_source:
        # A display projection is not a safe cache/source identity.
        assert not observed
        assert 'filter skipped' in canonical.text().lower()
    else:
        assert observed and observed[0][1]['url'] == source
        assert CODE not in observed[0][0] and STATE not in observed[0][0]
    for text in _surfaces(row, events, messages, canonical).values():
        assert CODE not in text and STATE not in text


def test_signed_filter_source_is_never_reused_for_two_owners_or_repeated_reads(
        browser_world, monkeypatch):
    from lib.search import search_runtime
    from tofu_search.fetch import content_filter
    world, _ = browser_world
    called = []
    monkeypatch.setattr(search_runtime, 'ensure_search_runtime', lambda: None)
    monkeypatch.setattr(content_filter, 'filter_web_content',
                        lambda *a, **kw: called.append((a, kw)))
    source = 'https://a.test/read?X-Amz-Signature=SIGNED_FILTER_SYNTHETIC&page=2'
    world['script']['read_tab'] = ({'url': source, 'title': 'Page',
                                    'elements': [{'tag': 'p', 'text': 'A' * 1601}]}, None)
    for owner, device in [(OWNER, DEVICE), (OWNER, DEVICE), ('4199', 'device-two')]:
        world.update(owner=owner, device=device)
        row, events, messages, canonical = _run(
            world, 'browser_read_page', {'tab_id': 7, 'mode': 'text'},
            owner=owner, device=device)
        assert 'filter skipped' in canonical.text().lower()
        assert 'SIGNED_FILTER_SYNTHETIC' not in canonical.text()
        assert 'A' * 100 in canonical.text()
    assert not called


@pytest.mark.parametrize('deny_kind', ['policy_revoked', 'operator_ban'])
def test_filter_rechecks_original_url_and_withholds_on_denial(browser_world, monkeypatch, deny_kind):
    import lib.browser.access as access
    from lib.search import search_runtime, url_access
    from tofu_search.fetch import content_filter
    world, _ = browser_world
    source = 'https://a.test/unique-filter?page=2'
    calls = []
    monkeypatch.setattr(search_runtime, 'ensure_search_runtime', lambda: None)
    monkeypatch.setattr(content_filter, 'filter_web_content', lambda *a, **kw: calls.append((a, kw)))
    real = access.is_read_allowed
    checks = []
    def policy(owner, raw):
        if raw == source:
            checks.append(raw)
            if deny_kind == 'policy_revoked' and len(checks) > 1:
                return False
        return real(owner, raw)
    monkeypatch.setattr(access, 'is_read_allowed', policy)
    if deny_kind == 'operator_ban':
        monkeypatch.setattr(url_access, 'blocked_url_message',
                            lambda raw, **kw: 'synthetic ban' if raw == source else None)
    world['script']['read_tab'] = ({'url': source, 'title': 'Page',
                                    'elements': [{'tag': 'p', 'text': 'A' * 1601}]}, None)
    row, events, messages, canonical = _run(world, 'browser_read_page',
                                           {'tab_id': 7, 'mode': 'text'})
    assert source in checks
    assert not calls and 'browser_access_denied' in canonical.text()
    assert 'A' * 100 not in canonical.text()


def test_filter_budget_exhaustion_preserves_accepted_content_without_model_call(
        browser_world, monkeypatch):
    from types import SimpleNamespace
    from lib.search import search_runtime
    from tofu_search import llm_adapter
    from tofu_search.fetch import content_filter
    world, _ = browser_world
    calls = []
    monkeypatch.setattr(search_runtime, 'ensure_search_runtime', lambda: None)
    config = SimpleNamespace(filter_min_chars=0, filter_enabled=True,
                             has_llm=lambda: True, filter_mode='gate', filter_timeout=0.001)
    monkeypatch.setattr(content_filter, 'get_config', lambda: config)
    monkeypatch.setattr(content_filter, '_get_filter_cache', lambda _config: None)
    monkeypatch.setattr(llm_adapter, 'call_llm', lambda *a, **kw: calls.append((a, kw)))
    world['script']['read_tab'] = ({'url': 'https://a.test/normal', 'title': 'Page',
                                    'elements': [{'tag': 'p', 'text': 'A' * 1601}]}, None)
    row, events, messages, canonical = _run(world, 'browser_read_page',
                                           {'tab_id': 7, 'mode': 'text'})
    assert not calls and 'A' * 100 in canonical.text()
    assert 'LLM-filtered' not in canonical.text()


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
@pytest.mark.parametrize('navigation', ['existing', 'new', 'redirect'])
def test_navigation_projects_complete_known_value_before_url_shape_redaction(
        browser_world, monkeypatch, navigation, envelope):
    from lib.tool_results.credential_redaction import KnownCredentialRedactor
    world, _ = browser_world
    secret = 'ALPHA_SYNTHETIC&amp;segment=BETA_SYNTHETIC'
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor',
                        lambda **kwargs: KnownCredentialRedactor.build([('synthetic', secret)]))
    raw = f'https://a.test/callback?code={secret}&page=2'
    args = {'url': raw, 'new_tab': navigation == 'new'}
    if navigation != 'new':
        args['tab_id'] = 7
    if navigation == 'redirect':
        world['script']['navigate'] = ({'id': 31, 'url': raw,
                                         'redirectedToNewTab': True}, None)
    row, events, messages, canonical = _run(world, 'browser_navigate', args, envelope=envelope)
    command = next(params for name, params, _ in world['calls']
                   if name in ('create_tab', 'navigate'))
    assert command['url'] == raw
    for output in _surfaces(row, events, messages, canonical).values():
        assert 'ALPHA_SYNTHETIC' not in output and 'BETA_SYNTHETIC' not in output


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
@pytest.mark.parametrize('kind', ['click', 'select', 'app_state'])
def test_full_known_values_are_projected_before_handler_display_clipping(
        browser_world, monkeypatch, kind, envelope):
    from lib.tool_results.credential_redaction import KnownCredentialRedactor
    world, _ = browser_world
    secret = 'KNOWN_CLIPPING_SYNTHETIC_ABCDEF'
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor',
                        lambda **kwargs: KnownCredentialRedactor.build([('synthetic', secret)]))
    if kind == 'click':
        world['script']['click_element'] = ({'clicked': True, 'text': 'x' * 50 + secret}, None)
        name, args = 'browser_click', {'tab_id': 7, 'selector': '#ok'}
    elif kind == 'select':
        world['script']['select_option'] = ({'selected': False, 'options': ['x' * 30 + secret]}, None)
        name, args = 'browser_select_option', {'tab_id': 7, 'selector': '#select', 'option': 'x'}
    else:
        world['script']['get_app_state'] = ({'globalVars': {'item': 'x' * 190 + secret}}, None)
        name, args = 'browser_read_page', {'tab_id': 7, 'mode': 'app_state'}
    row, events, messages, canonical = _run(world, name, args, envelope=envelope)
    for output in _surfaces(row, events, messages, canonical).values():
        assert 'KNOWN_CLIP' not in output


@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
def test_read_elements_rechecks_returned_original_url_before_publication(browser_world, envelope):
    world, _ = browser_world
    world['tabs'][0]['url'] = 'https://a.test/allowed'
    world['script']['get_interactive_elements'] = ({
        'url': 'https://denied.example/?code=DENIED_ELEMENT_SYNTHETIC',
        'title': 'DENIED ELEMENT TITLE',
        'elements': [{'tag': 'button', 'text': 'DENIED ELEMENT BODY', 'selector': '#x'}],
    }, None)
    row, events, messages, canonical = _run(
        world, 'browser_read_page', {'tab_id': 7, 'mode': 'elements'}, envelope=envelope)
    for output in _surfaces(row, events, messages, canonical).values():
        assert 'DENIED ELEMENT TITLE' not in output
        assert 'DENIED ELEMENT BODY' not in output
        assert 'DENIED_ELEMENT_SYNTHETIC' not in output
        assert 'denied' in output.lower()


def test_pending_tab_with_no_url_is_withheld_without_hiding_other_tabs(browser_world):
    world, _ = browser_world
    world['raw_tabs'] = [
        {'id': 6, 'title': 'PENDING TITLE SYNTHETIC', 'url': ''},
        {'id': 7, 'title': 'Ordinary tab', 'url': 'https://a.test/page?q=hello'},
    ]
    row, events, messages, canonical = _run(world)
    text = canonical.text()
    assert 'Open tabs (1 shown, 1 withheld)' in text
    assert 'Ordinary tab' in text and 'https://a.test/page?q=hello' in text
    assert 'PENDING TITLE SYNTHETIC' not in text


def test_tab_list_uses_the_same_operator_ban_as_cached_title_display(browser_world, monkeypatch):
    from lib.search import url_access
    world, _ = browser_world
    # Restore the real refusal producer so this test proves the shared
    # pre-hook operator-ban path, not a policy stub.
    monkeypatch.setattr(url_access, 'blocked_url_message', world['blocked_url_message'])
    monkeypatch.setattr(url_access, '_entries', lambda: ['denied.example'])
    world['raw_tabs'] = [
        {'id': 6, 'title': 'BANNED TAB TITLE', 'url': 'https://denied.example/private'},
        {'id': 7, 'title': 'Allowed tab', 'url': 'https://a.test/page'},
    ]
    row, events, messages, canonical = _run(world)
    text = canonical.text()
    assert 'BANNED TAB TITLE' not in text and 'denied.example' not in text
    assert 'Allowed tab' in text and '1 withheld' in text


def test_navigation_redirect_to_banned_destination_does_not_publish_its_title_or_url(
        browser_world, monkeypatch):
    from lib.search import url_access
    world, _ = browser_world
    monkeypatch.setattr(url_access, 'blocked_url_message', world['blocked_url_message'])
    monkeypatch.setattr(url_access, '_entries', lambda: ['denied.example'])
    world['script']['navigate'] = ({
        'id': 7, 'url': 'https://denied.example/private?code=NAV_DENIED_SYNTHETIC',
        'title': 'NAV DENIED TITLE', 'status': 'complete'}, None)
    row, events, messages, canonical = _run(
        world, 'browser_navigate', {'tab_id': 7, 'url': 'https://a.test/home'})
    text = canonical.text()
    assert 'NAV DENIED TITLE' not in text and 'NAV_DENIED_SYNTHETIC' not in text
    assert 'denied.example' not in text and '[destination withheld by policy]' in text
    assert next(p for n, p, _ in world['calls'] if n == 'navigate')['url'] == 'https://a.test/home'


@pytest.mark.parametrize('tool_name', ['browser_research_page', 'browser_devtools'])
@pytest.mark.parametrize('envelope', ['legacy', 'v2'])
def test_research_and_devtools_task_outputs_receive_the_same_projection(
        browser_world, monkeypatch, tool_name, envelope):
    world, _ = browser_world
    import lib.browser.dispatch as dispatch
    output = (f'{tool_name} result\\nFinal URL: {URL}\\n'
              f'Ordinary text page=2')
    monkeypatch.setattr(dispatch, 'execute_browser_tool',
                        lambda *args, **kwargs: output)
    row, events, messages, canonical = _run(
        world, tool_name, {'url': URL, 'action': 'console_read'}, envelope=envelope)
    for text in _surfaces(row, events, messages, canonical).values():
        assert CODE not in text and STATE not in text
        assert 'Final URL: https://a.test/' in text and 'page=2' in text


def test_operator_policy_exception_fails_closed_without_echoing_browser_url(monkeypatch):
    from lib.search import url_access
    def unreadable():
        raise RuntimeError('synthetic policy store unavailable')
    monkeypatch.setattr(url_access, '_entries', unreadable)
    result = url_access.url_argument_blocklist_hook(
        'browser_navigate', {'url': f'https://a.test/?code={CODE}'}, {})
    assert result is not None and result.action == 'block'
    assert CODE not in result.message and 'https://' not in result.message
    assert 'URL safety policy' in result.message
