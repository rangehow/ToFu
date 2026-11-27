"""Actual fetch tool dispatch with a controlled Requests transport, no sockets."""
import requests
import pytest

pytestmark = pytest.mark.unit


def test_fetch_tool_blocks_normalized_relative_redirect_before_transport(monkeypatch):
    import lib
    import tofu_search.config as config_module
    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.fetch import core, utils
    from lib.tasks_pkg.handlers.search import _core, _handlers
    from tests.tasks_pkg.test_fetch_http_failure_evidence import dispatch_fetch
    from tests.tasks_pkg.test_tool_timeout_recovery import recovery_task

    seen = []
    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        response = requests.Response()
        response.url = request.url
        response.request = request
        response._content_consumed = True
        response._content = b''
        if request.url.endswith('/start'):
            response.status_code = 302
            response.headers['Location'] = '/public/%2e%2e/private/secret.json'
        else:
            response.status_code = 200
            response.headers['Content-Type'] = 'application/json'
            response._content = b'{"evidence":"synthetic permitted source"}'
        return response

    rule = 'example.test/private'
    config = SearchConfig(requests_transport=transport, skip_domains={rule},
                          block_private_addresses=False, proxy_url='',
                          proxy_dual_attempt=False)
    monkeypatch.setattr(config_module, '_global_config', config)
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {rule})
    monkeypatch.setattr(utils, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_host_is_safe', lambda _host: True)
    monkeypatch.setattr(core, '_get_reader', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_authenticated_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(_core, 'filter_web_content', lambda value, **_k: value)
    task = recovery_task(_handlers._handle_fetch_url, 'read_only', 'v2')
    with bind_call_config(config):
        row, messages, _ = dispatch_fetch(task, {'url': 'https://example.test/start'})
    assert seen == ['https://example.test/start']
    assert row.get('fetched') is not True
    assert 'private' in str(messages).lower()

    allowed_task = recovery_task(_handlers._handle_fetch_url, 'read_only', 'v2')
    with bind_call_config(config):
        row, messages, _ = dispatch_fetch(allowed_task, {'url': 'https://example.test/public.json'}, 1)
    assert seen == ['https://example.test/start', 'https://example.test/public.json']
    assert 'synthetic permitted source' in str(messages)


def test_real_search_handler_filters_canonical_ban_from_engine_results(monkeypatch):
    import lib
    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.search import orchestrator
    from lib.tasks_pkg.handlers.search import _core, _handlers

    banned = 'https://xn--mnich-kva.example/private'
    allowed = 'https://public.example/pipeline-parallel'
    rows = [
        {'url': banned, 'title': 'pipeline parallel banned', 'snippet': 'pipeline parallel', 'source': 'DDG-HTML'},
        {'url': allowed, 'title': 'pipeline parallel permitted', 'snippet': 'pipeline parallel', 'source': 'DDG-HTML'},
    ]
    cfg = SearchConfig(skip_domains={'münich.example'})
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', {'münich.example'})
    monkeypatch.setattr(orchestrator, 'search_ddg_html', lambda *_a, **_kw: rows)
    monkeypatch.setattr(orchestrator, 'as_completed', lambda futures, **_kw: iter(futures))
    actual_search = orchestrator.perform_web_search
    def isolated_engine_search(query, **kwargs):
        return actual_search(query, user_question=kwargs.get('user_question', ''),
                             freshness=kwargs.get('freshness', ''), engines=['DDG-HTML'],
                             fetch_pages=False, filter_pages=False, rerank=False,
                             deepen=False, config=cfg)
    monkeypatch.setattr(_core, 'perform_web_search', isolated_engine_search)
    monkeypatch.setattr(_handlers, 'append_event', lambda *_a, **_k: None)
    task = {'id': 'search-ban-test', '_userId': 17, 'lastUserQuery': 'pipeline parallel',
            'aborted': False}
    round_entry = {}
    with bind_call_config(cfg):
        _, text, _ = _handlers._handle_web_search(
            task, {}, 'web_search', 'search-1', {'query': 'pipeline parallel', 'vertical': 'off'},
            1, round_entry, {}, None, False)
    assert banned not in text and 'banned' not in text
    assert allowed in text
    assert [item['url'] for item in round_entry['results']] == [allowed]
