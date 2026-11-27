"""Browser transport keeps HTTP outcomes separate from extracted page text."""
import pytest

import lib.browser.fetch as browser_fetch

pytestmark = pytest.mark.unit
URL = 'https://example.test/page'


@pytest.fixture
def transport(monkeypatch):
    state = {'result': {'url': URL, 'title': 'fixture',
                        'text': '{"message":"API rate limit exceeded"}',
                        'mainDocument': {'status': 200, 'retryAfter': None}},
             'error': None}
    monkeypatch.setattr(browser_fetch, 'is_extension_connected', lambda *a, **k: True)
    monkeypatch.setattr('lib.browser.protocol.client_protocol', lambda *a: {'profile': ''})
    monkeypatch.setattr('lib.browser.protocol.require_capabilities', lambda *a: {})
    monkeypatch.setattr('lib.browser.access.require_access', lambda *a, **k: None)
    monkeypatch.setattr(browser_fetch, 'send_browser_command',
                        lambda *a, **k: (state['result'], state['error']))
    return state


def outcome():
    return browser_fetch.fetch_url_via_browser_outcome(
        URL, client_id='fixture-device', owner_user_id='41')


def legacy():
    return browser_fetch.fetch_url_via_browser(
        URL, client_id='fixture-device', owner_user_id='41')


@pytest.mark.parametrize('status', [403, 429, 404, 500])
def test_http_error_has_real_status_and_no_legacy_success(transport, status):
    transport['result']['mainDocument'] = {'status': status, 'retryAfter': '60'}
    receipt = outcome()
    assert (receipt.kind, receipt.http_status, receipt.retry_after) == ('http_error', status, '60')
    assert receipt.content and 'rate limit' in receipt.content
    assert legacy() is None


def test_200_json_is_not_classified_by_body(transport):
    receipt = outcome()
    assert (receipt.kind, receipt.http_status) == ('ok', 200)
    assert 'rate limit' in receipt.content
    assert 'rate limit' in legacy()


@pytest.mark.parametrize('metadata', [None, {}, {'status': None}, {'status': True},
                                       {'status': '200'}, {'status': 700}])
def test_old_or_malformed_extension_is_unknown_not_success(transport, metadata):
    transport['result']['mainDocument'] = metadata
    receipt = outcome()
    assert (receipt.kind, receipt.http_status, receipt.retry_after) == ('unknown', None, None)
    assert receipt.content and 'rate limit' in receipt.content
    assert legacy() is None


def test_raw_html_consumer_can_validate_wire_metadata_without_transforming_html():
    raw = {'url': URL, 'html': '<html>literal bytes</html>',
           'mainDocument': {'status': 429, 'retryAfter': '60'}}
    assert browser_fetch.browser_fetch_document_http(raw) == (429, '60')
    assert raw['html'] == '<html>literal bytes</html>'
    assert browser_fetch.browser_fetch_document_http({'html': raw['html']}) == (None, None)
    assert browser_fetch.browser_fetch_document_http(None) == (None, None)
    assert browser_fetch.browser_fetch_document_http({**raw, 'url': 'chrome://settings'}) == (None, None)
    assert browser_fetch.browser_fetch_document_http({**raw, 'url': True}) == (None, None)


def test_old_extension_can_recover_after_receipt_upgrade(transport):
    transport['result'].pop('mainDocument')
    assert outcome().kind == 'unknown'
    assert legacy() is None
    transport['result']['mainDocument'] = {'status': 200, 'retryAfter': None}
    assert outcome().kind == 'ok'
    assert legacy()


@pytest.mark.parametrize('header,expected', [
    ('00060', '60'), ('0' * 5000, '0'), ('9' * 5000, None),
    ('secret\r\nSet-Cookie: value', None),
    ('Wed, 21 Oct 2015 07:28:00 GMT', 'Wed, 21 Oct 2015 07:28:00 GMT'),
])
def test_retry_after_accepts_only_safe_http_values(transport, header, expected):
    transport['result']['mainDocument'] = {'status': 429, 'retryAfter': header}
    assert outcome().retry_after == expected


def test_denied_initial_or_final_url_never_publishes_content_or_http_status(transport, monkeypatch):
    def deny(_owner, target, **_kwargs):
        if target.endswith('/blocked'):
            raise PermissionError('denied')
    monkeypatch.setattr('lib.browser.access.require_access', deny)
    transport['result']['url'] = 'https://example.test/blocked'
    receipt = outcome()
    assert (receipt.kind, receipt.http_status, receipt.content) == ('denied', None, None)
    receipt = browser_fetch.fetch_url_via_browser_outcome(
        'https://example.test/blocked', client_id='fixture-device', owner_user_id='41')
    assert (receipt.kind, receipt.http_status, receipt.content) == ('denied', None, None)


def test_operator_policy_refusal_survives_the_structured_transport(transport):
    transport['error'] = 'browser_policy_unenforceable: cannot safely enforce policy'
    receipt = outcome()
    assert (receipt.kind, receipt.reason, receipt.http_status, receipt.content) == (
        'unavailable', 'browser_policy_unenforceable', None, None)
    assert legacy() is None


def test_disconnected_and_command_failure_are_not_http_status(transport, monkeypatch):
    monkeypatch.setattr(browser_fetch, 'is_extension_connected', lambda *a, **k: False)
    receipt = outcome()
    assert (receipt.kind, receipt.reason, receipt.http_status) == ('unavailable', 'extension_offline', None)
    monkeypatch.setattr(browser_fetch, 'is_extension_connected', lambda *a, **k: True)
    transport['error'] = 'device disconnected'
    receipt = outcome()
    assert (receipt.kind, receipt.reason, receipt.http_status) == ('unavailable', 'command_failed', None)
