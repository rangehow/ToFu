"""Browser final-document status reaches the real fetch and search consumers."""
from contextlib import nullcontext

import pytest

import lib.browser.access as browser_access
import lib.browser.content as browser_content
import lib.browser.cookie_capture as cookie_capture
import lib.browser.fetch as browser_fetch
import lib.browser.protocol as browser_protocol
import lib.browser.queue as browser_queue
import lib.search.search_bridge as search_bridge
import lib.tasks_pkg.handlers.search._core as host_core
import lib.tasks_pkg.handlers.search._handlers as handlers
from lib.browser.fetch import BrowserFetchOutcome
from tofu_search.fetch import core as fetch_core
from tofu_search.fetch import http as fetch_http
from tofu_search.search.browser_fallback import search_via_browser

pytestmark = pytest.mark.unit

URL = 'https://reference.example/browser-document'
SIBLING = 'https://reference.example/browser-sibling.json'
BODY = 'Usable synthetic browser document content for the reader.'
HTML = '<html><body><article>' + BODY + '</article></body></html>'


@pytest.fixture
def browser(monkeypatch):
    state = {
        'status': 200,
        'retry': None,
        'body': BODY,
        'pages': {URL: BODY, SIBLING: '{"sibling":"BROWSER_SIBLING_OK"}'},
        'statuses': {URL: 200, SIBLING: 200},
        'htmls': {},
        'calls': [],
        'routes': [],
    }

    monkeypatch.setattr(browser_fetch, 'is_extension_connected', lambda *a, **k: True)
    monkeypatch.setattr(browser_protocol, 'client_protocol', lambda *a, **k: {'profile': 'fixture'})
    monkeypatch.setattr(browser_protocol, 'require_capabilities', lambda *a, **k: None)
    monkeypatch.setattr(browser_access, 'require_access', lambda *a, **k: None)
    monkeypatch.setattr(browser_content.net, '_response_allowed', lambda *a, **k: True)
    monkeypatch.setattr(cookie_capture, 'looks_like_login_wall', lambda *a, **k: False)
    monkeypatch.setattr(search_bridge, 'browser_file_handoff_enabled', lambda: False)
    monkeypatch.setattr(search_bridge, 'bind_search_browser', lambda **k: nullcontext(None))
    monkeypatch.setattr(host_core, 'filter_web_content', lambda text, **k: text)
    monkeypatch.setattr(host_core, '_stage_binary_asset',
                        lambda *a, **k: pytest.fail('browser HTTP failure reached staging'))
    monkeypatch.setattr(fetch_core, '_should_fetch', lambda url, diag=None: True)
    monkeypatch.setattr(fetch_core, '_get_reader', lambda *a, **k: None)
    monkeypatch.setattr(fetch_core, '_try_playwright_fallback', lambda *a, **k: None)
    monkeypatch.setattr(fetch_core, '_try_authenticated_fetch', lambda *a, **k: None)
    monkeypatch.setattr(fetch_core, 'get_auth_source_provider', lambda: None)

    def anonymous_forbidden(url, timeout, **kwargs):
        raise fetch_http.HttpError(403, url)

    monkeypatch.setattr(fetch_core, '_do_request', anonymous_forbidden)

    def send(command, params, **kwargs):
        target = params['url']
        state['calls'].append(target)
        state['routes'].append((kwargs.get('client_id'), kwargs.get('owner_user_id')))
        text = state['pages'].get(target, BODY)
        status = state['statuses'].get(target, state['status'])
        result = {'url': target, 'title': 'fixture', 'text': text,
                  'html': state['htmls'].get(
                      target, f'<html><body>{text}</body></html>')}
        if status is not None:
            result['mainDocument'] = {
                'status': status,
                'retryAfter': state['retry'] if status == 429 else None}
        return result, None

    monkeypatch.setattr(browser_fetch, 'send_browser_command', send)
    monkeypatch.setattr(browser_queue, 'send_browser_command', send)
    provider = search_bridge._ChatuiBrowserProvider(
        user_id='1', client_id='fixture-browser', profile='fixture', bound=True)
    monkeypatch.setattr(provider, 'is_connected', lambda: True)
    monkeypatch.setattr(fetch_http, 'get_browser_provider', lambda: provider)
    import importlib
    browser_fallback = importlib.import_module('tofu_search.search.browser_fallback')
    monkeypatch.setattr(browser_fallback, 'get_browser_provider', lambda: provider)
    state['provider'] = provider
    return state


def _fetch(state, monkeypatch, url=URL, status=200, body=BODY, retry='60'):
    state.update(status=status, body=body, retry=retry)
    state['pages'][url] = body
    state['statuses'][url] = status
    diagnostics = {}
    result = fetch_core.fetch_page_content(url, max_chars=0, diag=diagnostics)
    return result, diagnostics


@pytest.mark.parametrize('status', [403, 404, 500])
def test_http_failure_status_is_typed_and_not_content(browser, monkeypatch, status):
    result, diagnostics = _fetch(browser, monkeypatch, status=status)
    assert result is None
    assert diagnostics['http_status'] == status
    assert diagnostics['reason'] == f'http_{status}'
    assert not diagnostics.get('browser_status_unknown')


def test_429_keeps_retry_after_and_error_body_as_evidence(browser, monkeypatch):
    result, diagnostics = _fetch(
        browser, monkeypatch, status=429,
        body='{"message":"API rate limit exceeded"}')
    assert result is None
    assert diagnostics['http_status'] == 429
    assert diagnostics['retry_after'] == '60'
    assert 'rate limit' in diagnostics['browser_body']
    assert diagnostics['reason'] == 'http_429'


def test_browser_route_identity_is_preserved(browser, monkeypatch):
    _fetch(browser, monkeypatch, status=200)
    assert browser['routes'] == [('fixture-browser', '1')]


def test_200_body_text_is_not_used_to_guess_status(browser, monkeypatch):
    body = '{"message":"API rate limit exceeded"}'
    result, diagnostics = _fetch(browser, monkeypatch, status=200, body=body)
    assert result and 'rate limit' in result
    assert 'http_status' not in diagnostics
    assert not diagnostics.get('browser_status_unknown')


def test_missing_status_preserves_content_and_marks_unknown(browser, monkeypatch):
    browser['statuses'][URL] = None
    diagnostics = {}
    browser['pages'][URL] = BODY
    result = fetch_core.fetch_page_content(URL, max_chars=0, diag=diagnostics)
    assert result and BODY in result
    assert diagnostics['browser_status_unknown'] is True
    assert 'http_status' not in diagnostics
    assert 'browser_body' not in diagnostics


def test_owner_denial_is_not_a_successful_empty_result(browser, monkeypatch):
    monkeypatch.setattr(
        browser_access, 'require_access',
        lambda *a, **k: (_ for _ in ()).throw(PermissionError('denied')))
    result, diagnostics = _fetch(browser, monkeypatch)
    assert result is None
    assert diagnostics['reason'] == 'browser_access_denied'


def test_policy_unenforceable_is_explicit_and_not_empty_success(browser, monkeypatch):
    monkeypatch.setattr(
        browser_fetch, 'fetch_url_via_browser_outcome',
        lambda *a, **k: BrowserFetchOutcome(
            'unavailable', reason='browser_policy_unenforceable'))
    result, diagnostics = _fetch(browser, monkeypatch)
    assert result is None
    assert diagnostics['reason'] == 'browser_policy_unenforceable'
    assert 'cannot be enforced' in diagnostics['detail']


def test_model_projection_marks_unknown_and_keeps_body(browser, monkeypatch):
    browser['statuses'][URL] = None
    browser['pages'][URL] = BODY
    rows = []
    monkeypatch.setattr(handlers, '_finalize_tool_round',
                        lambda task, rn, row, results, **kwargs: rows.extend(results))
    task = {'id': 'status-consumer', 'convId': 'status-consumer', '_userId': 1,
            'lastUserQuery': 'read it', 'aborted': False, 'toolRounds': []}
    _, content, ok = handlers._handle_fetch_url(
        task, {}, 'fetch_url', 'tc-unknown', {'url': URL}, 1, {}, {}, '', False)
    assert ok is True
    assert BODY in str(content)
    assert 'HTTP status unknown' in str(content)
    assert 'HTTP 200' not in str(content)
    assert getattr(content, 'canonical', None) is not None
    assert content.canonical.source_coverage == 'unknown'
    assert rows and rows[0]['fetched'] is True
    assert 'unknown' in rows[0]['source'].lower()


def test_model_projection_429_is_error_evidence(browser, monkeypatch):
    browser['statuses'][URL] = 429
    browser['retry'] = '3600'
    rows = []
    monkeypatch.setattr(handlers, '_finalize_tool_round',
                        lambda task, rn, row, results, **kwargs: rows.extend(results))
    task = {'id': 'status-consumer', 'convId': 'status-consumer', '_userId': 1,
            'lastUserQuery': 'read it', 'aborted': False, 'toolRounds': []}
    _, content, ok = handlers._handle_fetch_url(
        task, {}, 'fetch_url', 'tc-429', {'url': URL}, 1, {}, {}, '', False)
    assert ok is False
    text = str(content)
    assert '429' in text and ('3600' in text or 'Retry-After' in text)
    assert rows and rows[0]['fetched'] is False


def test_mixed_batch_keeps_each_status_and_siblings(browser, monkeypatch):
    browser['statuses'][URL] = 429
    browser['retry'] = '3600'
    rows = []
    monkeypatch.setattr(handlers, '_finalize_tool_round',
                        lambda task, rn, row, results, **kwargs: rows.extend(results))
    task = {'id': 'status-consumer', 'convId': 'status-consumer', '_userId': 1,
            'lastUserQuery': 'read them', 'aborted': False, 'toolRounds': []}
    _, content, ok = handlers._handle_fetch_url(
        task, {}, 'fetch_url', 'tc-batch',
        {'urls': [{'url': URL}, {'url': SIBLING}]}, 1, {}, {}, '', False)
    text = str(content)
    assert ok is True
    assert '429' in text and ('3600' in text or 'Retry-After' in text)
    assert 'BROWSER_SIBLING_OK' in text
    assert [row['fetched'] for row in rows] == [False, True]


def test_playwright_policy_refusal_is_explicit_and_not_empty(browser, monkeypatch):
    from tofu_search.fetch.playwright_pool import PlaywrightPolicyRefusal

    monkeypatch.setattr(fetch_core, '_is_known_spa', lambda url: True)
    monkeypatch.setattr(fetch_core, '_try_playwright_fallback',
                        lambda *a, **k: (_ for _ in ()).throw(
                            PlaywrightPolicyRefusal('render refused by owner ban')))
    diagnostics = {}
    assert fetch_core.fetch_page_content(URL, max_chars=0, diag=diagnostics) is None
    assert diagnostics['reason'] == 'browser_policy_unenforceable'
    assert 'render refused' in diagnostics['detail']
    assert browser['calls'] == [], 'policy refusal must not start another browser attempt'


def test_legacy_text_provider_is_preserved_as_unknown(monkeypatch):
    class LegacyProvider:
        def is_connected(self):
            return True

        def fetch_url(self, url, *, max_chars=None, timeout=15):
            return 'legacy useful text'

    monkeypatch.setattr(fetch_http, 'get_browser_provider', lambda: LegacyProvider())
    result = fetch_http.try_browser_fetch_outcome(URL, 0)
    assert result.kind == 'unknown'
    assert result.text == 'legacy useful text'
    assert result.http_status is None
    assert fetch_http.try_browser_fetch(URL, 0) == 'legacy useful text'


def test_search_policy_refusal_does_not_fall_through_to_other_browser(browser):
    calls = []
    browser['provider'].search = lambda *a, **k: calls.append(1) or []
    browser['provider'].fetch_html_outcome = lambda *a, **k: BrowserFetchOutcome(
        'unavailable', reason='browser_policy_unenforceable')
    assert search_via_browser('synthetic', max_results=8) == []
    assert calls == []


@pytest.mark.parametrize('status', [200, 403, 429, 404, 500, None])
def test_raw_html_consumer_keeps_html_and_does_not_parse_http_errors(browser, monkeypatch, status):
    serp = 'https://html.duckduckgo.com/html/?q=synthetic'
    browser['statuses'][serp] = status
    browser['pages'][serp] = (
        '<html><body><a class="result__a" href="https://example.test/result">'
        'Synthetic result</a></body></html>')
    browser['htmls'][serp] = browser['pages'][serp]
    search_calls = []
    browser['provider'].search = lambda *a, **k: search_calls.append(1) or []
    outcome = browser['provider'].fetch_html_outcome(
        'https://html.duckduckgo.com/html/?q=synthetic')
    assert outcome.kind == ('ok' if status == 200 else
                            'unknown' if status is None else 'http_error')
    assert outcome.content == browser['pages']['https://html.duckduckgo.com/html/?q=synthetic']
    results = search_via_browser('synthetic', max_results=8)
    if status == 200:
        assert results
        assert all('HTTP status unknown' not in row['source'] for row in results)
    elif status is not None:
        assert results == []
        assert search_calls == [], 'must not fall through to another browser search'
    else:
        assert results
        assert all('HTTP status unknown' in row['source'] for row in results)
