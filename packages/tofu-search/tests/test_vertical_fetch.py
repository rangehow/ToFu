"""Tests for the vertical _fetch_json helper, the npm repo-URL .git-strip fix,
and the LLM content-filter legacy idle hint.
"""

import pytest

from tofu_search.search.vertical import base
from tofu_search.search.vertical import npm as npm_mod
from tofu_search.search.vertical.base import _FETCH_FAILED, _fetch_json


class FakeResp:
    def __init__(self, status_code=200, json_data=None, raise_json=False):
        self.status_code = status_code
        self._json = json_data
        self._raise_json = raise_json

    @property
    def ok(self):
        return 200 <= self.status_code < 300

    def json(self):
        if self._raise_json:
            raise ValueError("bad json")
        return self._json


# ── _fetch_json ──

def test_fetch_json_success(monkeypatch):
    monkeypatch.setattr(base, "http_get",
                        lambda url, **kw: FakeResp(200, {"ok": True}))
    assert _fetch_json("https://api/x") == {"ok": True}


def test_fetch_json_http_error_returns_sentinel(monkeypatch):
    monkeypatch.setattr(base, "http_get", lambda url, **kw: FakeResp(404))
    assert _fetch_json("https://api/x") is _FETCH_FAILED


def test_fetch_json_request_exception_returns_sentinel(monkeypatch):
    def boom(url, **kw):
        raise ConnectionError("down")
    monkeypatch.setattr(base, "http_get", boom)
    assert _fetch_json("https://api/x") is _FETCH_FAILED


def test_fetch_json_parse_error_returns_sentinel(monkeypatch):
    monkeypatch.setattr(base, "http_get",
                        lambda url, **kw: FakeResp(200, raise_json=True))
    assert _fetch_json("https://api/x") is _FETCH_FAILED


def test_fetch_json_retries_once_on_429(monkeypatch):
    calls = []
    seq = [FakeResp(429), FakeResp(200, {"recovered": True})]

    def fake_get(url, **kw):
        calls.append(1)
        return seq[len(calls) - 1]

    monkeypatch.setattr(base, "http_get", fake_get)
    monkeypatch.setattr(base.time, "sleep", lambda s: None)  # no real wait
    assert _fetch_json("https://api/x") == {"recovered": True}
    assert len(calls) == 2


def test_fetch_json_429_gives_up_after_one_retry(monkeypatch):
    calls = []

    def fake_get(url, **kw):
        calls.append(1)
        return FakeResp(429)

    monkeypatch.setattr(base, "http_get", fake_get)
    monkeypatch.setattr(base.time, "sleep", lambda s: None)
    assert _fetch_json("https://api/x") is _FETCH_FAILED
    assert len(calls) == 2  # initial + one retry, then stop


# ── npm repo-URL .git strip (regression for the .rstrip('.git') char-set bug) ──

@pytest.mark.parametrize("repo_in,expected", [
    ("git+https://github.com/user/digit.git", "https://github.com/user/digit"),
    ("git://github.com/user/repo.git", "https://github.com/user/repo"),
    # The old .rstrip('.git') would have mangled a trailing 'digit' → 'di'.
    ("https://github.com/user/digit", "https://github.com/user/digit"),
])
def test_npm_repo_url_git_strip(monkeypatch, repo_in, expected):
    payload = {
        "name": "pkg", "description": "d",
        "dist-tags": {"latest": "1.0.0"},
        "versions": {"1.0.0": {}},
        "repository": {"url": repo_in},
        "homepage": "", "readme": "",
        "maintainers": [],
    }
    monkeypatch.setattr(base, "_fetch_json", lambda *a, **k: payload)
    out = npm_mod.search("pkg", {})
    assert out is not None
    assert f"**Repository**: {expected}" in out["content"]


# ── LLM content-filter idle hint ──

def test_filter_batch_legacy_idle_hint(monkeypatch):
    import tofu_search.fetch.content_filter as cf
    from tofu_search import configure

    configure(llm_api_key="sk-test", filter_min_chars=0)

    captured = {}

    class FakePool:
        def __init__(self, max_workers):
            captured["max_workers"] = max_workers

        def __enter__(self):
            return self

        def __exit__(self, *a):
            return False

        def submit(self, fn, *a, **kw):
            class _F:
                def result(self_inner):
                    return "cleaned"
            return _F()

    monkeypatch.setattr(cf, "ThreadPoolExecutor", FakePool)
    monkeypatch.setattr(cf, "as_completed", lambda futs: list(futs))

    items = [(f"https://e{i}.com", "x" * 5000) for i in range(25)]
    cf.filter_web_contents_batch(items, query="q")
    assert captured["max_workers"] == 8  # reuse hint, no active-call ceiling


def test_stock_falls_over_from_query1_to_query2(monkeypatch):
    from tofu_search.search.vertical import stock as stock_mod
    seen_urls = []

    def fake_get(url, **kw):
        seen_urls.append(url)
        if 'query1.finance.yahoo.com' in url:
            return FakeResp(429)
        return FakeResp(200, {
            'chart': {'result': [{
                'meta': {
                    'symbol': 'AAPL', 'currency': 'USD', 'exchangeName': 'NMS',
                    'longName': 'Apple Inc.', 'regularMarketPrice': 225.5,
                    'previousClose': 220.0,
                },
                'indicators': {'quote': [{'close': [225.5]}]},
                'timestamp': [1733011200],
            }]},
        })

    monkeypatch.setattr(base, "http_get", fake_get)
    out = stock_mod.search('AAPL', {})
    assert out is not None
    assert out['source'] == 'Yahoo Finance'
    assert 'Apple Inc.' in out['content']
    assert len(seen_urls) == 2
    assert 'query1.finance.yahoo.com' in seen_urls[0]
    assert 'query2.finance.yahoo.com' in seen_urls[1]


def test_arxiv_uses_https_endpoint(monkeypatch):
    from tofu_search.search.vertical import arxiv as arxiv_mod
    seen_urls = []

    class _AtomResp:
        ok = True
        status_code = 200
        text = (
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<feed xmlns="http://www.w3.org/2005/Atom">'
            '<entry>'
            '<id>http://arxiv.org/abs/1706.03762v7</id>'
            '<title>Attention Is All You Need</title>'
            '<summary>Transformer architecture.</summary>'
            '<published>2017-06-12T00:00:00Z</published>'
            '<author><name>Ashish Vaswani</name></author>'
            '</entry></feed>'
        )

    def fake_get(url, **kw):
        seen_urls.append(url)
        return _AtomResp()

    monkeypatch.setattr(base, "http_get", fake_get)
    out = arxiv_mod.search('1706.03762', {})
    assert out is not None
    assert seen_urls == ['https://export.arxiv.org/api/query']


def test_academic_verticals_fall_back_to_openalex(monkeypatch):
    import json
    from tofu_search.search.vertical import arxiv as arxiv_mod
    from tofu_search.search.vertical import doi as doi_mod
    from tofu_search.search.vertical import semantic_scholar as s2_mod

    work = {
        'id': 'https://openalex.org/W2626778328',
        'display_name': 'Attention Is All You Need',
        'publication_year': 2017,
        'cited_by_count': 120000,
        'doi': 'https://doi.org/10.48550/arXiv.1706.03762',
        'abstract_inverted_index': {'Attention': [0], 'wins.': [1]},
    }

    class _Resp:
        def __init__(self, status, payload=None):
            self.status_code = status
            self._payload = payload
            self.text = json.dumps(payload) if payload is not None else ''

        @property
        def ok(self):
            return 200 <= self.status_code < 300

        def json(self):
            return self._payload or {}

    def fake_get(url, **kw):
        if 'api.openalex.org/works/https://doi.org/' in url:
            return _Resp(200, work)
        if 'api.openalex.org/works' in url:
            return _Resp(200, {'results': [work]})
        return _Resp(429)

    monkeypatch.setattr(base, 'http_get', fake_get)
    monkeypatch.setattr(base.time, 'sleep', lambda _s: None)

    a = arxiv_mod.search('1706.03762', {})
    assert a and a['source'] == 'OpenAlex (arXiv fallback)' and 'Attention wins.' in a['content']

    d = doi_mod.search('10.48550/arXiv.1706.03762', {})
    assert d and d['source'] == 'OpenAlex' and 'Attention Is All You Need' in d['content']

    s = s2_mod.search('Attention Is All You Need', {'mode': 'related'})
    assert s and s['source'] == 'OpenAlex' and s['items'][0]['arxiv_id'] == '1706.03762'


def test_news_reference_and_code_free_text_verticals(monkeypatch):
    import json
    from tofu_search.search.vertical import search_vertical_domain

    rss = (
        '<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel>'
        '<item><title>AI Search Breakthrough</title>'
        '<link>https://news.example/ai-search</link>'
        '<description>Keyless news feed.</description>'
        '<pubDate>Tue, 01 Dec 2026 09:00:00 GMT</pubDate><source>Wire</source></item>'
        '</channel></rss>'
    )

    class _Resp:
        def __init__(self, text='', payload=None):
            self.status_code = 200
            self._payload = payload
            self.text = json.dumps(payload) if payload is not None else text

        @property
        def ok(self):
            return True

        def json(self):
            return self._payload or {}

    def fake_get(url, **kw):
        if 'news.google.com' in url or 'bing.com/news' in url:
            return _Resp(text=rss)
        if 'wikipedia.org/w/api.php' in url:
            if (kw.get('params') or {}).get('list') == 'search':
                return _Resp(payload={'query': {'search': [
                    {'title': 'Retrieval-augmented generation', 'snippet': 'RAG combines search.'},
                ]}})
            return _Resp(payload={'query': {'pages': {'1': {
                'title': 'Retrieval-augmented generation',
                'extract': 'RAG improves factual grounding.',
            }}}})
        if 'api.github.com/search/repositories' in url:
            return _Resp(payload={'items': [
                {'full_name': 'vllm-project/vllm', 'html_url': 'https://github.com/vllm-project/vllm',
                 'stargazers_count': 50000, 'language': 'Python', 'description': 'Fast LLM serving'},
            ]})
        if 'api.stackexchange.com/2.3/search/advanced' in url:
            return _Resp(payload={'items': [
                {'title': 'How does asyncio TaskGroup cancel tasks?',
                 'link': 'https://stackoverflow.com/questions/12345/taskgroup',
                 'score': 42, 'answer_count': 3, 'is_answered': True, 'tags': ['python']},
            ]})
        return _Resp(payload={})

    monkeypatch.setattr(base, 'http_get', fake_get)

    news_res = search_vertical_domain('news', 'AI search')
    assert news_res and news_res['items'][0]['url'] == 'https://news.example/ai-search'

    ref_res = search_vertical_domain('reference', 'Retrieval-augmented generation')
    assert ref_res and 'RAG improves factual grounding.' in ref_res['content']

    code_res = search_vertical_domain('code', 'Python asyncio TaskGroup cancellation')
    assert code_res and any('vllm-project/vllm' in it['title'] for it in code_res['items'])
    assert any('stackoverflow.com/questions/12345' in it['url'] for it in code_res['items'])
