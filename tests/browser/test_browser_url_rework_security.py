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
    {'id': 7, 'title': f'bad {URL}', 'url': ''},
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
    'https://a.test/\npath', 'https:///missing-host',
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
        'mainLinks': [{'text': 'Next', 'href': '/next?code=LINK_SYNTHETIC'}],
        'forms': [{'method': 'GET', 'action': '/submit?state=FORM_SYNTHETIC'}]}, None)
    row, events, messages, canonical = _run(world, 'browser_read_page',
                                           {'tab_id': 7, 'mode': 'auto'})
    for text in _surfaces(row, events, messages, canonical).values():
        assert 'LINK_SYNTHETIC' not in text and 'FORM_SYNTHETIC' not in text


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


def test_unbound_label_does_not_echo_unverified_query():
    from lib.browser.display import browser_tool_display
    label = browser_tool_display('browser_navigate', {
        'url': f'https://a.test/path?q={KNOWN}'})
    assert KNOWN not in label and 'https://a.test/path' in label
