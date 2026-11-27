"""Operator-banned listings cannot vouch for a search engine's other rows.

These are synthetic, offline public-entrypoint replays.  The batch gate remains
an engine-health heuristic, not a general per-result relevance guarantee.
"""
import base64
import html
import socket
from collections import Counter
from copy import deepcopy
from types import SimpleNamespace

import pytest

from tofu_search import SearchConfig, perform_web_search
from tofu_search.search import _common, orchestrator
from tofu_search.search.engines.bing import _parse_bing

pytestmark = pytest.mark.unit

QUERY = 'quasarbot-cli GitHub QuasarBot integration'
BAN = {'url': 'https://banned.example/manual', 'title': QUERY,
       'snippet': 'project integration', 'source': 'Bing'}
JUNK = {'url': 'https://travel.example/fukuoka', 'title': '福冈市旅游指南',
        'snippet': '福冈交通、美食推荐', 'source': 'Bing'}
MATCH = {'url': 'https://code.example/quasarbot-cli', 'title': QUERY,
         'snippet': 'quasarbot-cli integration documentation', 'source': 'Bing'}


@pytest.fixture
def offline(monkeypatch):
    attempts = []
    fetched = []

    def forbidden(*args, **kwargs):
        attempts.append('network')
        raise AssertionError('this replay must not access the network')

    for name in ('getaddrinfo', 'create_connection'):
        monkeypatch.setattr(socket, name, forbidden)
    for name in ('connect', 'connect_ex', 'sendto'):
        monkeypatch.setattr(socket.socket, name, forbidden)
    monkeypatch.setattr(_common, 'engine_circuit', _common._EngineCircuit())
    for name in ('search_bing', 'search_brave', 'search_ddg_html',
                 'search_ddg_api', 'search_searxng', 'search_marginalia',
                 'search_via_browser'):
        monkeypatch.setattr(orchestrator, name, lambda *args, **kwargs: [])
    monkeypatch.setattr(orchestrator, 'xhs_search_available', lambda: False)
    # Preserve real monotonic time; avoid sleeping for a retry that is entirely fake.
    monotonic = orchestrator.time.monotonic
    monkeypatch.setattr(orchestrator, 'time', SimpleNamespace(monotonic=monotonic,
                                                            sleep=lambda _: None))

    def fetch(url, **kwargs):
        fetched.append(url)
        if 'travel.example' in url:
            return '福冈旅游和交通介绍。' * 20
        return 'quasarbot-cli GitHub QuasarBot integration documentation. ' * 20

    monkeypatch.setattr(orchestrator, 'fetch_page_content', fetch)
    yield fetched
    assert attempts == [], f'unexpected DNS/socket attempts: {attempts}'


def search(*, bans=None, engines=('Bing',), fetch_pages=True, query=QUERY,
           deadline=5, **config_overrides):
    config = SearchConfig(search_deadline_secs=deadline,
                          skip_domains=set(bans or ()),
                          gateway_url='', gateway_api_key='', gateway_sources=[],
                          **config_overrides)
    return perform_web_search(query, max_results=10, engines=engines,
                              fetch_pages=fetch_pages, filter_pages=False,
                              rerank=False, deepen=False, config=config)


def assert_no_banned_leak(result):
    # Diagnostics may say how many were blocked, but cannot repeat banned content.
    assert BAN['url'] not in repr(result)
    assert BAN['url'] not in repr(result._unverified_candidates)
    assert BAN['url'] not in repr(result._engine_breakdown)
    assert BAN['url'] not in repr(result._search_diag)


@pytest.mark.parametrize('banned_first', [True, False])
def test_banned_identifier_cannot_admit_unrelated_batch(monkeypatch, offline, banned_first):
    rows = [BAN, JUNK] if banned_first else [JUNK, BAN]
    original = deepcopy(rows)
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: rows)
    result = search(bans={'banned.example'})
    print(f'OFFLINE_REPLAY banned_first={banned_first} '
          f'allowed_junk_fake_fetches={offline.count(JUNK["url"])} '
          f'banned_fake_fetches={offline.count(BAN["url"])} '
          f'unverified={len(result._unverified_candidates)}')
    assert offline == []
    assert not result and not result._unverified_candidates
    diag = result._search_diag
    assert diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert diag['unrelated_serps']['Bing']['result_count'] == 1
    assert diag['unrelated_serps']['Bing']['titles'] == [JUNK['title']]
    assert_no_banned_leak(result)
    assert rows == original


@pytest.mark.parametrize('order', [
    ('ban', 'match', 'junk'), ('ban', 'junk', 'match'),
    ('match', 'ban', 'junk'), ('match', 'junk', 'ban'),
    ('junk', 'ban', 'match'), ('junk', 'match', 'ban'),
])
def test_allowed_match_preserves_identity_rank_and_other_candidates(monkeypatch, offline, order):
    by_name = {'ban': BAN, 'match': MATCH, 'junk': JUNK}
    rows = [dict(by_name[name]) for name in order]
    original = deepcopy(rows)
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: rows)
    result = search(bans={'banned.example'})
    assert Counter(offline) == Counter([MATCH['url'], JUNK['url']])
    match = next(row for row in result if row['url'] == MATCH['url'])
    assert (match['title'], match['snippet'], match['source']) == (
        MATCH['title'], MATCH['snippet'], MATCH['source'])
    assert match['source_rank'] == order.index('match') + 1
    assert match['sources'] == ['Bing']
    assert [r['url'] for r in result._unverified_candidates] == [JUNK['url']]
    assert [r['url'] for r in result._engine_breakdown['Bing']] == [
        by_name[name]['url'] for name in order if name != 'ban']
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert not result._search_diag['unrelated_serps']
    assert_no_banned_leak(result)
    assert rows == original


def test_duplicates_are_counted_as_observations_but_allowed_url_is_fetched_once(monkeypatch, offline):
    rows = [dict(BAN), dict(MATCH), dict(BAN), dict(MATCH)]
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: rows)
    result = search(bans={'banned.example'})
    assert offline == [MATCH['url']]
    assert [r['url'] for r in result] == [MATCH['url']]
    assert result[0]['source_rank'] == 2
    assert [r['url'] for r in result._engine_breakdown['Bing']] == [MATCH['url']] * 2
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 2}
    assert_no_banned_leak(result)


@pytest.mark.parametrize('rows,expected_blocked,empty', [
    ([], {}, ['Bing']), ([BAN], {'Bing': 1}, []),
])
def test_empty_and_all_blocked_batches_are_distinct(monkeypatch, offline, rows, expected_blocked, empty):
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: rows)
    result = search(bans={'banned.example'})
    assert not result and not offline
    assert result._search_diag['engine_empty'] == empty
    assert result._search_diag['engine_blocklist_rejected'] == expected_blocked
    assert not result._search_diag['unrelated_serps']
    if rows:
        assert result._search_diag['engine_ok'] == ['Bing']
        assert result._search_diag['reason'] == 'no_usable_evidence'
        assert 'block' in result._search_diag['reason_detail'].lower()
    assert_no_banned_leak(result)


@pytest.mark.parametrize('entry,url', [
    ('example.test/private', 'https://example.test/%2570rivate/manual'),
    ('example.test/private', 'https://example.test/public/%2e%2e/private/manual'),
    ('example.test/private', 'https://example.test/%FF/private'),
    ('example.test/private', 'https://example.test\\@other.test/manual'),
])
def test_encoded_or_indeterminate_ban_cannot_vouch_for_junk(monkeypatch, offline, entry, url):
    blocked = dict(BAN, url=url)
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [blocked, JUNK])
    result = search(bans={entry})
    assert offline == []
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert result._search_diag['unrelated_serps']['Bing']['result_count'] == 1
    assert url not in repr(result._search_diag)


def test_empty_policy_and_fetch_skip_are_not_operator_bans(monkeypatch, offline):
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [MATCH, JUNK])
    result = search(fetch_skip_domains={'code.example'})
    assert MATCH['url'] in {r['url'] for r in result}
    assert MATCH['url'] in offline
    assert result._search_diag['engine_blocklist_rejected'] == {}
    assert not result._search_diag['unrelated_serps']


def test_multi_engine_outcomes_and_scope_remain_distinct(monkeypatch, offline):
    from tofu_search.search._common import EngineUnavailable

    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [BAN, JUNK])
    monkeypatch.setattr(orchestrator, 'search_brave', lambda *args: [dict(MATCH, source='Brave')])
    monkeypatch.setattr(orchestrator, 'search_ddg_api', lambda *args: [])
    monkeypatch.setattr(orchestrator, 'search_searxng', lambda *args: EngineUnavailable('circuit_open'))
    def failed(*args):
        raise OSError('synthetic engine failure')
    monkeypatch.setattr(orchestrator, 'search_ddg_html', failed)
    result = search(bans={'banned.example'},
                    engines=['Bing', 'Brave', 'DDG-API', 'DDG-HTML', 'SearXNG'])
    assert offline == [MATCH['url']]
    assert [r['url'] for r in result] == [MATCH['url']]
    diag = result._search_diag
    assert diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert set(diag['unrelated_serps']) == {'Bing'}
    assert diag['engine_empty'] == ['DDG-API']
    assert set(diag['engine_errors']) == {'DDG-HTML'}
    assert diag['engine_error_facts']['DDG-HTML'] == {'kind': 'error'}
    assert diag['engine_unavailable'] == {'SearXNG': 'circuit_open'}
    assert diag['engine_ok'] == ['Brave']
    assert result[0]['source'] == 'Brave'
    assert result[0]['sources'] == ['Brave']
    assert_no_banned_leak(result)


def test_search_site_constraint_is_not_broadened(monkeypatch, offline):
    outside = dict(MATCH, url='https://outside.example/quasarbot-cli')
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [BAN, outside, MATCH])
    result = search(bans={'banned.example'}, query=QUERY + ' site:code.example')
    assert offline == [MATCH['url']]
    assert [r['url'] for r in result] == [MATCH['url']]
    assert result[0]['source_rank'] == 3
    assert result._search_diag['constraint_rejected'] == 2
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}


@pytest.mark.parametrize('source', ['DDG-HTML', 'Brave', 'Browser'])
@pytest.mark.parametrize('with_match', [False, True])
def test_recovery_batches_apply_same_ban_before_gate(monkeypatch, offline, source, with_match):
    rows = [dict(BAN), dict(JUNK)] + ([dict(MATCH)] if with_match else [])
    if source == 'Browser':
        monkeypatch.setattr(orchestrator, 'search_via_browser', lambda *args: rows)
    else:
        calls = []
        name = 'search_ddg_html' if source == 'DDG-HTML' else 'search_brave'
        def engine(*args):
            calls.append(1)
            return [] if len(calls) == 1 else rows
        monkeypatch.setattr(orchestrator, name, engine)
    result = search(bans={'banned.example'}, engines=None, deadline=45)
    assert result._search_diag['engine_blocklist_rejected'] == {source: 1}
    assert source in result._search_diag['fallback_attempts']
    assert BAN['url'] not in offline
    if with_match:
        assert MATCH['url'] in offline
        assert MATCH['url'] in {r['url'] for r in result}
        assert source not in result._search_diag['unrelated_serps']
    else:
        assert offline == []
        assert result._search_diag['unrelated_serps'][source]['result_count'] == 1
    assert_no_banned_leak(result)


def test_bing_decoded_destination_keeps_original_url_and_ban(monkeypatch, offline):
    blocked = 'https://example.test/%2570rivate/manual'
    allowed = 'https://example.test/public/quasarbot-cli?x=%2F'
    def wrapper(url):
        payload = base64.urlsafe_b64encode(url.encode()).decode().rstrip('=')
        return 'https://www.bing.com/ck/a?u=a1' + payload
    text = ''.join(
        '<li class="b_algo"><h2><a href="' + html.escape(wrapper(url), quote=True)
        + '">' + html.escape(QUERY) + '</a></h2><p>quasarbot-cli integration documentation</p></li>'
        for url in (blocked, allowed))
    rows = _parse_bing(SimpleNamespace(text=text))
    assert [r['url'] for r in rows] == [blocked, allowed]
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: rows)
    result = search(bans={'example.test/private'})
    assert offline == [allowed]
    assert [r['url'] for r in result] == [allowed]
    assert result[0]['source_rank'] == 2
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert blocked not in repr(result._search_diag)


@pytest.mark.parametrize('reverse', [False, True])
def test_duplicate_allowed_url_across_engines_keeps_receipts_and_single_fetch(monkeypatch, offline, reverse):
    first = dict(MATCH, source='DDG-HTML')
    second = dict(MATCH, source='Bing')
    monkeypatch.setattr(orchestrator, 'search_ddg_html', lambda *args: [BAN, first])
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [second, BAN])
    # Engines/fetches are real futures; choose only their observation order.
    def completion_order(futures, **kwargs):
        received = list(futures)
        return iter(reversed(received) if reverse else received)
    monkeypatch.setattr(orchestrator, 'as_completed', completion_order)
    result = search(bans={'banned.example'}, engines=['DDG-HTML', 'Bing'])
    assert offline == [MATCH['url']]
    assert len(result) == 1
    assert set(result[0]['sources']) == {'DDG-HTML', 'Bing'}
    assert result[0]['engine_count'] == 2
    assert result[0]['source'] in ('DDG-HTML', 'Bing')
    assert result[0]['source_rank'] == (2 if result[0]['source'] == 'DDG-HTML' else 1)
    assert result._engine_breakdown == {
        'DDG-HTML': [{'url': MATCH['url'], 'title': MATCH['title']}],
        'Bing': [{'url': MATCH['url'], 'title': MATCH['title']}],
    }
    assert result._search_diag['engine_blocklist_rejected'] == {'DDG-HTML': 1, 'Bing': 1}
    assert_no_banned_leak(result)


def test_query_without_identifier_can_still_fetch_unrelated_allowed_row(monkeypatch, offline):
    # A lexical engine-health gate cannot promise zero false fetches.
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [BAN, JUNK])
    result = search(bans={'banned.example'}, query='best pizza')
    assert offline == [JUNK['url']]
    assert not result._search_diag['unrelated_serps']
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert [r['url'] for r in list(result) + result._unverified_candidates] == [JUNK['url']]
    assert_no_banned_leak(result)


def test_invalid_operator_rule_is_fail_closed_without_exposing_rows(monkeypatch, offline):
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [BAN, MATCH])
    result = search(bans={'example.test:bad-port'})
    assert not result and not offline
    assert not result._unverified_candidates
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 2}
    assert not result._search_diag['unrelated_serps']
    assert_no_banned_leak(result)


def test_fetch_exception_is_not_reported_as_a_successful_page(monkeypatch, offline):
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [BAN, MATCH])
    def failed_fetch(url, **kwargs):
        offline.append(url)
        raise OSError('synthetic fetch failure')
    monkeypatch.setattr(orchestrator, 'fetch_page_content', failed_fetch)
    result = search(bans={'banned.example'})
    assert offline == [MATCH['url']]
    assert [r['url'] for r in result] == [MATCH['url']]
    assert not result[0].get('full_content')
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert_no_banned_leak(result)


@pytest.mark.parametrize('identifier_field', ['title', 'snippet', 'url', 'full_content'])
def test_no_banned_field_can_vouch_for_an_allowed_row(monkeypatch, offline, identifier_field):
    blocked = {'url': 'https://banned.example/manual', 'title': 'Manual',
               'snippet': 'Reference guide', 'source': 'Bing'}
    blocked[identifier_field] = (('https://banned.example/' if identifier_field == 'url' else '')
                                 + 'quasarbot-cli')
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [blocked, JUNK])
    result = search(bans={'banned.example'})
    assert offline == []
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert result._search_diag['unrelated_serps']['Bing']['titles'] == [JUNK['title']]


def test_dict_subclass_cannot_disagree_with_candidate_policy(monkeypatch, offline):
    # The accumulator copies provider mappings with dict(row), so gate policy
    # must inspect that same URL rather than a spoofable overridden .get().
    class SpoofedGet(dict):
        def get(self, key, default=None):
            return 'https://allowed.example/manual' if key == 'url' else super().get(key, default)
    blocked = SpoofedGet(BAN)
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [blocked, JUNK])
    result = search(bans={'banned.example'})
    assert offline == []
    assert result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert result._search_diag['unrelated_serps']['Bing']['result_count'] == 1


def test_concurrent_calls_use_only_their_own_operator_policy(monkeypatch, offline):
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier
    from tofu_search.config import get_config

    ready = Barrier(2)
    def engine(*args):
        ready.wait(timeout=5)
        return [dict(BAN), dict(JUNK)]
    calls = []
    def fetch(url, **kwargs):
        calls.append((frozenset(get_config().skip_domains), url))
        return '福冈旅游和交通介绍。' * 20
    monkeypatch.setattr(orchestrator, 'search_bing', engine)
    monkeypatch.setattr(orchestrator, 'fetch_page_content', fetch)
    with ThreadPoolExecutor(max_workers=2) as pool:
        forbidden = pool.submit(search, bans={'banned.example'})
        permitted = pool.submit(search)
        blocked_result = forbidden.result()
        allowed_result = permitted.result()
    assert not blocked_result and not blocked_result._unverified_candidates
    assert blocked_result._search_diag['engine_blocklist_rejected'] == {'Bing': 1}
    assert blocked_result._search_diag['unrelated_serps']['Bing']['result_count'] == 1
    assert allowed_result._search_diag['engine_blocklist_rejected'] == {}
    assert Counter(calls) == Counter([(frozenset(), BAN['url']), (frozenset(), JUNK['url'])])
