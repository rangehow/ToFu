"""Engine-delivered bodies can supply evidence without opening another URL.

These offline controls exercise the real search and model-facing formatter. The
transport fixture fails if search tries an additional network request. They do
not change the separate known limitation for content absent from the SERP.
"""

import pytest
import requests

from tofu_search import SearchConfig, perform_web_search
from tofu_search.search import orchestrator
from tofu_search.search.format import format_search_for_tool_response

pytestmark = pytest.mark.unit


def row(title, body, path, snippet='说明'):
    return {'url': 'https://guide.example/' + path, 'title': title,
            'snippet': snippet, 'full_content': body, 'source': 'Bing'}


PROVIDER_BODIES = [
    ('wxclawbot-cli GitHub WeChat ClawBot',
     row('微信机器人命令行安装指南', 'wxclawbot-cli WeChat ClawBot installation. ' * 10, 'manual-one'),
     'wxclawbot-cli'),
    ('"S5M2" firmware',
     row('相机固件安装指南', 'S5M2 firmware installation instructions. ' * 10, 'manual-two'),
     'S5M2'),
    ('C++ atomics',
     row('原子操作教程', 'C++ atomics in the standard library. ' * 10, 'manual-three'),
     'C++'),
]

TRANSLATIONS = [
    ('"artificial intelligence" standard', '人工智能标准'),
    ('"renewable energy" regulations', 'Normes des énergies renouvelables'),
    ('"machine learning" overview', 'Aprendizaje automático'),
    ('"renewable energy" regulations', 'Clean power guidelines'),
    ('"energía renovable" legislación', 'Renewable power laws'),
    ('"state-of-the-art machine learning" overview', 'Avances recientes en aprendizaje automático'),
    ('"real-time machine translation" overview', 'Interpretação automática simultânea'),
]

UNRELATED_QUERIES = [
    'wxclawbot-cli GitHub WeChat ClawBot', '"wxclawbot-cli" GitHub',
    '"S5M2" firmware', '"C++" atomics', '"https://docs.example/manual/product"',
    '"S5M2 firmware manual"', '"WeChat ClawBot"', '"artificial intelligence" standard',
]


def search(monkeypatch, query, rows, *, skip_domains=(), fetch_pages=True):
    requests = []
    fetch_calls = []
    engine_calls = []

    def forbidden_fetch(url, **kwargs):
        fetch_calls.append(url)
        raise AssertionError('An already supplied body must not enter the fetch path')

    monkeypatch.setattr(orchestrator, 'fetch_page_content', forbidden_fetch)

    def forbidden_request(_adapter, _wire, request, **kwargs):
        requests.append(request.url)
        raise AssertionError('An already provided body must not trigger an extra request')

    def bing(actual_query, n, freshness):
        engine_calls.append((actual_query, freshness))
        return [dict(item) for item in rows]

    monkeypatch.setattr(orchestrator, 'search_bing', bing)
    config = SearchConfig(search_deadline_secs=5, requests_transport=forbidden_request,
                          proxy_url='', proxy_dual_attempt=False, skip_domains=set(skip_domains))
    result = perform_web_search(query, engines=['Bing'], freshness='week', fetch_pages=fetch_pages,
                                filter_pages=False, rerank=False, deepen=False, config=config)
    assert engine_calls == [(query, 'week')]
    assert not fetch_calls and not requests
    return result, format_search_for_tool_response(result, query=query)


@pytest.mark.parametrize('query,candidate,identifier', PROVIDER_BODIES)
def test_already_supplied_body_verifies_a_distinctive_identifier_without_new_request(
        monkeypatch, query, candidate, identifier):
    result, rendered = search(monkeypatch, query, [candidate])
    assert [item['url'] for item in result] == [candidate['url']]
    assert result[0]['relevance'] == 'lexical_match'
    assert result[0]['relevance_evidence']['sources']['body']['status'] == 'lexical_match'
    assert result[0]['relevance_evidence']['query'] == query
    assert result[0]['relevance_evidence']['provider'] == 'Bing'
    assert candidate['url'] in rendered and identifier in rendered
    assert 'Bing' not in result._search_diag['unrelated_serps']


@pytest.mark.parametrize('query,candidate,identifier', PROVIDER_BODIES)
def test_snippet_with_identifier_survives_snippets_only_without_request(
        monkeypatch, query, candidate, identifier):
    candidate = dict(candidate, snippet=candidate['full_content'])
    candidate.pop('full_content')
    result, rendered = search(monkeypatch, query, [candidate], fetch_pages=False)
    assert [item['url'] for item in result] == [candidate['url']]
    assert result[0]['relevance'] == 'lexical_match'
    assert result[0]['relevance_evidence']['sources']['serp']['status'] == 'lexical_match'
    assert identifier in rendered and not result[0].get('full_content')


@pytest.mark.parametrize('query', UNRELATED_QUERIES)
def test_unrelated_already_received_body_is_not_evidence(monkeypatch, query):
    candidate = row('福冈市旅游指南', '福冈交通、景点、美食、酒店和旅游建议。' * 20, 'travel')
    result, rendered = search(monkeypatch, query, [candidate])
    assert not result and result._search_diag['usable_count'] == 0
    assert candidate['url'] not in [item['url'] for item in result]
    assert not any(item.get('relevance') == 'lexical_match'
                   for item in result._unverified_candidates)
    if result._unverified_candidates:
        assert 'not evidence of relevance or absence' in rendered


@pytest.mark.parametrize('query,title', TRANSLATIONS)
def test_translated_already_received_body_stays_unverified(monkeypatch, query, title):
    candidate = row(title, (title + '。详细说明。') * 20, 'translation')
    result, rendered = search(monkeypatch, query, [candidate])
    assert not result and result._search_diag['usable_count'] == 0
    assert result._search_diag['unverified_count'] == 1
    assert result._unverified_candidates[0]['url'] == candidate['url']
    assert result._unverified_candidates[0]['relevance'] in ('unverified', 'weak_match')
    assert 'not evidence of relevance or absence' in rendered


def test_identifier_in_page_link_inventory_cannot_validate_body(monkeypatch):
    query = 'C++ atomics'
    candidate = row('Atomics overview',
        ('C# atomic operations on this platform. ' * 10)
        + '\n--- Page Links ---\n- C++ (https://guide.example/cpp)', 'links-only',
        snippet='Atomics operations')
    result, rendered = search(monkeypatch, query, [candidate])
    assert not result and result._search_diag['usable_count'] == 0
    assert not any(item.get('relevance') == 'lexical_match'
                   for item in result._unverified_candidates)
    assert 'not evidence' in rendered or 'not proof of absence' in rendered


def test_mixed_batch_does_not_promote_another_languages_atomics(monkeypatch):
    query = 'C++ atomics'
    good = row('C++ atomics', 'C++ atomics in the standard library. ' * 10,
               'cpp-good', snippet='C++ atomics')
    wrong = row('Atomics overview', 'C# atomics on the platform. ' * 10,
                'csharp-wrong', snippet='Atomics operations')
    result, rendered = search(monkeypatch, query, [good, wrong])
    assert [item['url'] for item in result] == [good['url']]
    assert [item['url'] for item in result._unverified_candidates] == [wrong['url']]
    assert result._unverified_candidates[0]['relevance'] != 'lexical_match'
    assert 'not evidence of relevance or absence' in rendered


def test_symbolic_identifier_does_not_bind_an_independent_or_branch(monkeypatch):
    query = 'C++ atomics OR S5M2 firmware'
    candidate = row('S5M2 firmware', 'S5M2 firmware installation. ' * 10,
                    'camera-branch', snippet='S5M2 firmware')
    result, rendered = search(monkeypatch, query, [candidate])
    assert [item['url'] for item in result] == [candidate['url']]
    assert result[0]['relevance'] == 'lexical_match'
    assert 'S5M2' in rendered


def test_identifier_only_in_url_does_not_verify_generic_listing(monkeypatch):
    query = 'C++ atomics'
    candidate = row('Atomics overview', 'C# atomics on the platform. ' * 10,
                    'C++/wrong', snippet='Atomics operations')
    result, rendered = search(monkeypatch, query, [candidate])
    assert not result and result._search_diag['usable_count'] == 0
    assert result._unverified_candidates[0]['relevance'] != 'lexical_match'
    assert 'not evidence of relevance or absence' in rendered


def test_failed_existing_fetch_never_becomes_verified_evidence(monkeypatch):
    # The HTTP boundary is a synthetic transport; a failed real fetch path is
    # still different from a content verdict and never establishes relevance.
    from tofu_search.fetch import utils

    query = '"artificial intelligence" standard'
    url = 'https://guide.example/failing-translation'
    engine_row = {'url': url, 'title': '人工智能标准', 'snippet': '标准说明', 'source': 'Bing'}
    requests_sent = []

    def failing_transport(_adapter, _wire, request, **kwargs):
        requests_sent.append(request.url)
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 404
        response._content, response._content_consumed = b'not found', True
        return response

    monkeypatch.setattr(utils, '_host_is_safe', lambda host: host == 'guide.example')
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *a, **kw: [dict(engine_row)])
    config = SearchConfig(search_deadline_secs=5, requests_transport=failing_transport,
                          proxy_url='', proxy_dual_attempt=False)
    result = perform_web_search(query, engines=['Bing'], fetch_pages=True,
                                filter_pages=False, rerank=False, deepen=False, config=config)
    assert requests_sent == [url]
    assert not result and result._search_diag['usable_count'] == 0
    assert result._search_diag['reason'] == 'no_usable_evidence'
    assert result._unverified_candidates[0]['url'] == url
    assert not result._unverified_candidates[0].get('full_content')
    assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)


def test_supplied_body_on_user_blocklisted_url_never_reaches_model(monkeypatch):
    query, candidate, _identifier = PROVIDER_BODIES[0]
    result, rendered = search(monkeypatch, query, [candidate], skip_domains={'guide.example'})
    assert not result and not result._unverified_candidates
    assert candidate['url'] not in rendered
