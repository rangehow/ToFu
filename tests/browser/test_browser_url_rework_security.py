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
