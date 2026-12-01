"""Tests for the site-reader tier (tofu_search.fetch.readers) and its wiring
into fetch_page_content.

All offline: the Twitter syndication endpoint is monkeypatched via
``readers.http_get`` and the anonymous HTTP path via ``core._do_request`` — no
network. Covers:
  * syndication token generation (exact vectors from Vercel's JS algorithm),
  * URL → reader routing (status URL matches, non-status x.com does not),
  * tweet-result JSON parsing (valid / reply / quote / tombstone / empty),
  * a reader HIT short-circuits fetch_page_content,
  * a status URL on a fetch-quality-skipped host (x.com) is READ while a
    non-status x.com URL stays skipped,
  * an auth-source-connected skipped host bypasses the skip (ordering fix),
  * an operator ban (skip_domains) admits neither bypass.
"""

import pytest

import tofu_search.config as _config
from tofu_search.fetch import core, readers


class FakeResp:
    def __init__(self, status_code=200, json_data=None, raise_json=False, text=None):
        import json as _json
        self.status_code = status_code
        self._json = json_data
        self._raise_json = raise_json
        self.text = text if text is not None else (
            _json.dumps(json_data) if json_data is not None else ''
        )

    @property
    def ok(self):
        return 200 <= self.status_code < 300

    def json(self):
        if self._raise_json:
            raise ValueError('bad json')
        return self._json


# ── Fixtures ──────────────────────────────────────────────

@pytest.fixture(autouse=True)
def _clear_fetch_cache():
    """The fetch cache is a module singleton — clear it around each test so a
    cached reader result from one test can't satisfy the next."""
    from tofu_search.fetch.utils import _fetch_cache
    _fetch_cache._data.clear()
    yield
    _fetch_cache._data.clear()


# ── Token generation (exact vectors from yt-dlp PR #12107) ──

@pytest.mark.parametrize('tweet_id,expected', [
    ('1874097816571961839', '4jjngwkifa'),
    ('1674700676612386816', '42586mwa3uv'),
    ('1877747914073620506', '4jv4aahw36n'),
    ('1876710769913450647', '4jruzjz5lux'),
    ('1346554693649113090', '39ibqxei7mo'),
])
def test_syndication_token_vectors(tweet_id, expected):
    assert readers._syndication_token(tweet_id) == expected


def test_syndication_token_has_no_zeros_or_dots():
    tok = readers._syndication_token('1683920951807971329')
    assert '0' not in tok and '.' not in tok and tok


# ── URL → tweet id routing ──

@pytest.mark.parametrize('url,expected', [
    ('https://x.com/edent/status/719484841172054016', '719484841172054016'),
    ('https://twitter.com/jack/status/20', '20'),
    ('https://www.x.com/foo/status/12345', '12345'),
    ('https://mobile.twitter.com/foo/status/98765', '98765'),
    ('https://x.com/i/web/status/555', '555'),
    ('https://x.com/edent/status/719484841172054016?s=20&t=abc', '719484841172054016'),
    ('https://x.com/edent/status/123/photo/1', '123'),
])
def test_extract_tweet_id_matches(url, expected):
    assert readers.extract_tweet_id(url) == expected


@pytest.mark.parametrize('url', [
    'https://x.com/',
    'https://x.com/elonmusk',
    'https://x.com/search?q=python',
    'https://x.com/home',
    'https://example.com/foo/status/123',   # right shape, wrong host
    'https://youtube.com/watch?v=abc',
    '',
])
def test_extract_tweet_id_non_status_returns_none(url):
    assert readers.extract_tweet_id(url) is None


def test_get_reader_routes_status_url_to_twitter():
    reader = readers.get_reader('https://x.com/edent/status/719484841172054016')
    assert isinstance(reader, readers.TwitterReader)


def test_get_reader_non_status_returns_none():
    assert readers.get_reader('https://x.com/elonmusk') is None
    assert readers.get_reader('https://example.com/article') is None


# ── tweet-result JSON parsing ──

def test_parse_valid_tweet():
    data = {
        '__typename': 'Tweet',
        'text': 'Hello world',
        'created_at': '2016-04-11T11:18:48.000Z',
        'user': {'name': 'Terence Eden', 'screen_name': 'edent'},
    }
    out = readers.parse_tweet_result(data)
    assert 'Hello world' in out
    assert 'Terence Eden (@edent)' in out
    assert '2016-04-11' in out


def test_parse_tweet_screen_name_only():
    data = {'text': 'hi', 'user': {'screen_name': 'jack'}}
    out = readers.parse_tweet_result(data)
    assert '@jack' in out and 'hi' in out


def test_parse_reply_inlines_parent():
    data = {
        'text': 'my reply', 'user': {'screen_name': 'me'},
        'parent': {'text': 'original post', 'user': {'screen_name': 'them'}},
    }
    out = readers.parse_tweet_result(data)
    assert 'my reply' in out
    assert 'In reply to' in out
    assert 'original post' in out


def test_parse_quote_inlines_quoted():
    data = {
        'text': 'check this', 'user': {'screen_name': 'me'},
        'quoted_tweet': {'text': 'quoted thing', 'user': {'screen_name': 'src'}},
    }
    out = readers.parse_tweet_result(data)
    assert 'check this' in out
    assert 'Quoting' in out
    assert 'quoted thing' in out


def test_parse_tombstone_returns_none():
    data = {'__typename': 'TweetTombstone',
            'tombstone': {'text': {'text': 'This Post was deleted'}}}
    assert readers.parse_tweet_result(data) is None


def test_parse_empty_returns_none():
    assert readers.parse_tweet_result({}) is None
    assert readers.parse_tweet_result({'foo': 'bar'}) is None
    assert readers.parse_tweet_result(None) is None


# ── TwitterReader.read via mocked http_get ──

def test_reader_read_hit(monkeypatch):
    captured = {}

    def fake_get(url, **kw):
        captured['url'] = url
        captured['params'] = kw.get('params')
        return FakeResp(200, {
            'text': 'A tweet body', 'created_at': '2020-01-01T00:00:00.000Z',
            'user': {'name': 'Jane', 'screen_name': 'jane'},
        })

    monkeypatch.setattr(readers, 'http_get', fake_get)
    out = readers.TwitterReader().read('https://x.com/jane/status/999')
    assert out is not None
    assert 'A tweet body' in out and '@jane' in out
    # Reused the syndication endpoint + correct id/token params.
    assert captured['url'] == readers._SYNDICATION_URL
    assert captured['params']['id'] == '999'
    assert captured['params']['token']


def test_reader_read_http_error_returns_none(monkeypatch):
    monkeypatch.setattr(readers, 'http_get', lambda url, **kw: FakeResp(404))
    assert readers.TwitterReader().read('https://x.com/j/status/1') is None


def test_reader_read_tombstone_returns_none(monkeypatch):
    monkeypatch.setattr(readers, 'http_get',
                        lambda url, **kw: FakeResp(200, {'__typename': 'TweetTombstone'}))
    assert readers.TwitterReader().read('https://x.com/j/status/1') is None


def test_reader_read_request_exception_returns_none(monkeypatch):
    def boom(url, **kw):
        raise ConnectionError('down')
    monkeypatch.setattr(readers, 'http_get', boom)
    assert readers.TwitterReader().read('https://x.com/j/status/1') is None


def test_reader_read_truncates(monkeypatch):
    long_text = 'x' * 5000
    monkeypatch.setattr(readers, 'http_get',
                        lambda url, **kw: FakeResp(200, {
                            'text': long_text, 'user': {'screen_name': 'a'}}))
    out = readers.TwitterReader().read('https://x.com/a/status/1', max_chars=100)
    assert out.endswith('[…truncated]')
    assert len(out) < 200


# ── Integration: the fetch-quality skip yields to the reader tier ──

def test_fetch_page_content_reads_status_url_on_a_skipped_host(monkeypatch):
    """x.com is a built-in fetch-quality skip (NO_TEXT_DOMAINS), yet a *status*
    URL must be READ via the reader tier, which runs before the skip."""
    def fake_get(url, **kw):
        return FakeResp(200, {
            'text': 'Tweet via reader', 'user': {'screen_name': 'edent'}})

    monkeypatch.setattr(readers, 'http_get', fake_get)

    out = core.fetch_page_content('https://x.com/edent/status/719484841172054016')
    assert out is not None
    assert 'Tweet via reader' in out


def test_fetch_page_content_non_status_xcom_still_skipped(monkeypatch):
    """A non-status x.com URL has no reader match → the fetch-quality skip
    bites, says it is not a ban, and no network request is made."""
    def fail_request(*a, **kw):
        raise AssertionError('should not fetch a skipped non-status x.com URL')

    monkeypatch.setattr(core, '_do_request', fail_request)
    monkeypatch.setattr(readers, 'http_get',
                        lambda *a, **k: (_ for _ in ()).throw(
                            AssertionError('reader must not fire for non-status URL')))

    diag = {}
    assert core.fetch_page_content('https://x.com/elonmusk', diag=diag) is None
    assert diag['reason'] == 'fetch_skip'
    assert 'not a source ban' in diag['detail']


# ── Integration: auth-source connected domain bypasses the fetch-quality skip ──

def _connect_xcom_auth_source(monkeypatch):
    class FakeAuthProvider:
        def match_source(self, url):
            return {'domain': 'x.com', 'cookies': [{'name': 'a', 'value': 'b'}]}

        def get_source(self, domain):
            return None

    calls = {}

    def fake_auth_fetch(url, source, max_chars, timeout):
        calls['url'] = url
        return 'Authenticated page body that is long enough to be real content.'

    monkeypatch.setattr(core, 'get_auth_source_provider', lambda: FakeAuthProvider())
    monkeypatch.setattr(core, '_try_authenticated_fetch', fake_auth_fetch)
    return calls


def test_auth_source_bypasses_fetch_skip(monkeypatch):
    """A skipped host with connected auth cookies must be fetched via the auth
    path — proving the auth-source match runs BEFORE _should_fetch."""
    calls = _connect_xcom_auth_source(monkeypatch)
    # No reader match for a bare profile URL, so this exercises the auth path.
    out = core.fetch_page_content('https://x.com/someprofile')
    assert out is not None
    assert 'Authenticated page body' in out
    assert calls['url'] == 'https://x.com/someprofile'


def test_no_auth_no_reader_fetch_skip_holds(monkeypatch):
    """Control: without a reader match OR auth connection, a skipped host is not
    fetched (proves the bypasses above are load-bearing, not always-open)."""
    monkeypatch.setattr(core, 'get_auth_source_provider', lambda: None)
    monkeypatch.setattr(core, '_do_request',
                        lambda *a, **k: (_ for _ in ()).throw(
                            AssertionError('should not fetch a skipped host')))
    assert core.fetch_page_content('https://x.com/someprofile') is None


# ── Integration: an operator ban admits no bypass ──

def test_ban_refuses_a_reader_handled_status_url(monkeypatch):
    """skip_domains is source policy: the reader tier must not read a banned URL."""
    calls = []

    def fake_get(url, **kw):
        calls.append(url)
        return FakeResp(200, {'text': 'Tweet via reader', 'user': {'screen_name': 'edent'}})

    monkeypatch.setattr(readers, 'http_get', fake_get)
    _config.configure(skip_domains={'x.com'})

    diag = {}
    assert core.fetch_page_content(
        'https://x.com/edent/status/719484841172054016', diag=diag) is None
    assert diag['reason'] == 'skip_domain'
    assert calls == []


def test_ban_refuses_a_connected_auth_source(monkeypatch):
    calls = _connect_xcom_auth_source(monkeypatch)
    _config.configure(skip_domains={'x.com'})

    diag = {}
    assert core.fetch_page_content('https://x.com/someprofile', diag=diag) is None
    assert diag['reason'] == 'skip_domain'
    assert calls == {}


# ── New keyless official API readers (Wikipedia, StackExchange, HN, GitHub, OpenAlex) ──

def test_wikipedia_reader_matches_articles_and_skips_special_namespaces(monkeypatch):
    reader = readers.get_reader('https://en.wikipedia.org/wiki/Python_(programming_language)')
    assert isinstance(reader, readers.WikipediaReader)
    assert readers.get_reader('https://zh.m.wikipedia.org/wiki/%E4%BA%BA%E5%B7%A5%E6%99%BA%E8%83%BD') is reader
    assert readers.get_reader('https://en.wikipedia.org/wiki/Special:Search') is None

    captured = {}

    def fake_get(url, **kw):
        captured['url'] = url
        captured['params'] = kw.get('params')
        captured['headers'] = kw.get('headers')
        return FakeResp(200, {
            'query': {'pages': {'1': {'title': 'Python', 'extract': 'Python is a language.'}}},
        })

    monkeypatch.setattr(readers, 'http_get', fake_get)
    out = reader.read('https://en.wikipedia.org/wiki/Python_(programming_language)')
    assert out and '# Python' in out and 'Python is a language.' in out
    assert captured['url'] == 'https://en.wikipedia.org/w/api.php'
    assert 'TofuSearch' in captured['headers']['User-Agent']


def test_stackexchange_reader_fetches_question_and_answers(monkeypatch):
    reader = readers.get_reader('https://stackoverflow.com/questions/231767/what-does-yield-do')
    assert isinstance(reader, readers.StackExchangeReader)
    assert isinstance(readers.get_reader('https://unix.stackexchange.com/questions/999/test'),
                      readers.StackExchangeReader)

    def fake_get(url, **kw):
        if url.endswith('/answers'):
            return FakeResp(200, {'items': [
                {'score': 100, 'is_accepted': True, 'body': '<p>Yield creates a generator.</p>'},
            ]})
        return FakeResp(200, {'items': [
            {'title': 'What does yield do?', 'score': 12000, 'tags': ['python'],
             'body': '<p>Explain yield.</p>'},
        ]})

    monkeypatch.setattr(readers, 'http_get', fake_get)
    out = reader.read('https://stackoverflow.com/questions/231767/what-does-yield-do')
    assert out and 'What does yield do?' in out and '[Accepted]' in out
    assert 'Yield creates a generator.' in out


def test_hackernews_reader_reads_algolia_and_falls_back_to_firebase(monkeypatch):
    reader = readers.get_reader('https://news.ycombinator.com/item?id=42000001')
    assert isinstance(reader, readers.HackerNewsReader)
    assert readers.get_reader('https://news.ycombinator.com/newest') is None

    def fake_get(url, **kw):
        if 'algolia' in url:
            return FakeResp(503)
        return FakeResp(200, {'id': 42000001, 'title': 'Show HN: Tofu', 'by': 'alice',
                              'score': 250, 'url': 'https://example.org'})

    monkeypatch.setattr(readers, 'http_get', fake_get)
    out = reader.read('https://news.ycombinator.com/item?id=42000001')
    assert out and 'Show HN: Tofu' in out and 'Points: 250' in out


def test_github_api_reader_handles_issues_pulls_and_releases(monkeypatch):
    reader = readers.get_reader('https://github.com/python/cpython/issues/12345')
    assert isinstance(reader, readers.GitHubApiReader)
    assert isinstance(readers.get_reader('https://github.com/python/cpython/pull/42'),
                      readers.GitHubApiReader)
    assert isinstance(readers.get_reader('https://github.com/python/cpython/releases/tag/v3.13.0'),
                      readers.GitHubApiReader)
    assert readers.get_reader('https://github.com/python/cpython/blob/main/README.rst') is None

    def fake_get(url, **kw):
        if url.endswith('/comments'):
            return FakeResp(200, [{'user': {'login': 'core'}, 'created_at': '2026-12-01T00:00:00Z',
                                   'body': 'Fixed in main.'}])
        return FakeResp(200, {'title': 'Crash in parser', 'state': 'closed',
                              'user': {'login': 'rep'}, 'created_at': '2026-11-30T00:00:00Z',
                              'body': 'Repro here.'})

    monkeypatch.setattr(readers, 'http_get', fake_get)
    out = reader.read('https://github.com/python/cpython/issues/12345')
    assert out and '[Issue] Crash in parser' in out and 'Fixed in main.' in out


def test_openalex_paper_reader_reads_doi_and_openalex_urls(monkeypatch):
    reader = readers.get_reader('https://doi.org/10.48550/arXiv.1706.03762')
    assert isinstance(reader, readers.OpenAlexPaperReader)
    assert isinstance(readers.get_reader('https://openalex.org/W2626778328'),
                      readers.OpenAlexPaperReader)

    def fake_get(url, **kw):
        return FakeResp(200, {
            'id': 'https://openalex.org/W2626778328',
            'display_name': 'Attention Is All You Need',
            'publication_year': 2017,
            'cited_by_count': 120000,
            'doi': 'https://doi.org/10.48550/arXiv.1706.03762',
            'abstract_inverted_index': {'Transformer': [0], 'architecture.': [1]},
        })

    monkeypatch.setattr(readers, 'http_get', fake_get)
    out = reader.read('https://doi.org/10.48550/arXiv.1706.03762')
    assert out and 'Attention Is All You Need' in out and 'Transformer architecture.' in out
