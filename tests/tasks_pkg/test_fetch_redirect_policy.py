"""A source ban cannot fall through to a browser or binary handoff."""
import pytest

pytestmark = pytest.mark.unit


def test_redirect_ban_is_a_terminal_fetch_refusal(monkeypatch):
    from lib.tasks_pkg.handlers.search import _core

    def blocked(_url, **kwargs):
        kwargs['diag'].update(reason='skip_domain', detail='Blocked by owner: /private')
        return None

    def forbidden(*_args, **_kwargs):
        pytest.fail('a source ban must not be retried as a file or browser handoff')

    monkeypatch.setattr(_core, 'fetch_page_content', blocked)
    monkeypatch.setattr(_core, '_stage_binary_asset', forbidden)
    item = _core._fetch_url_one('https://example.test/start', '')
    assert item['page_content'] is None
    assert item['reason'] == 'rejected'
    assert '/private' in item['error_msg']
    assert not item['is_asset']


def test_banned_hop_never_reaches_shared_network_authority(monkeypatch):
    import requests
    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.fetch.utils import FetchDomainBlocked, _SSRFGuardAdapter
    from lib.search.network_transport import requests_transport

    def forbidden(*_args, **_kwargs):
        pytest.fail('banned hop reached shared route selection')

    monkeypatch.setattr('lib.proxy.network_route_candidates', forbidden)
    with bind_call_config(SearchConfig(requests_transport=requests_transport,
                                       skip_domains={'example.test/private'})):
        adapter = _SSRFGuardAdapter()
        try:
            req = requests.Request('GET', 'https://example.test/private/document').prepare()
            with pytest.raises(FetchDomainBlocked, match='skip_domains'):
                adapter.send(req)
        finally:
            adapter.close()


@pytest.mark.parametrize('mode', ['legacy', 'v2'])
def test_mixed_batch_keeps_refusal_and_success_without_retry(mode, monkeypatch):
    from lib.tasks_pkg.handlers.search import _core, _handlers
    from tests.tasks_pkg.test_fetch_http_failure_evidence import dispatch_fetch
    from tests.tasks_pkg.test_tool_timeout_recovery import recovery_task

    def fetch(url, *, diag, **_kwargs):
        if url.endswith('/blocked'):
            diag.update(reason='skip_domain', detail='Blocked by owner: /private')
            return None
        return '{"data":"the permitted source"}'

    def forbidden(*_args, **_kwargs):
        pytest.fail('banned redirect was retried as an asset')

    monkeypatch.setattr(_core, 'fetch_page_content', fetch)
    monkeypatch.setattr(_core, '_stage_binary_asset', forbidden)
    monkeypatch.setattr(_core, 'filter_web_content', lambda value, **_kwargs: value)
    task = recovery_task(_handlers._handle_fetch_url, 'read_only', mode)
    urls = ['https://example.test/blocked', 'https://example.test/safe.json']
    row, messages, settled = dispatch_fetch(task, {'urls': urls})
    assert row['status'] == 'done'
    assert [item['fetched'] for item in row['results']] == [False, True]
    assert '/private' in messages[0]['content']
    assert 'the permitted source' in messages[0]['content']
    assert settled[0].execution_status == 'ok'
    assert row['_cacheableResult'] is False
