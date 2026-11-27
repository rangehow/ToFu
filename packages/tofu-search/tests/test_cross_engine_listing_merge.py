"""Replay labeled duplicate listings through public search, without network.

A longer unrelated listing for the same URL must not erase the source that
actually supplied the query-specific title and fact. Labels describe only
these synthetic listings, not whether a public page really says the fact.
"""
from copy import deepcopy

import pytest

from tofu_search import SearchConfig, perform_web_search
from tofu_search.search import orchestrator

pytestmark = pytest.mark.unit

# Each good listing contains the stated synthetic fact. The discussion listing
# mentions the query but intentionally contains no answer. The second engine's
# duplicate contains only generic navigation, despite pointing at the same URL.
CASES = [
    ('oauth', 'OAuth PKCE code verifier', 'https://auth.example/oauth-pkce',
     'OAuth PKCE', 'The code verifier remains secret.', 'code verifier remains secret'),
    ('rfc', 'RFC 9110 HTTP semantics', 'https://standard.example/rfc/9110',
     'RFC 9110 semantics', 'Safe methods are read-only in intent.', 'Safe methods are read-only'),
    ('chinese', '天文探测器 校准指南', 'https://astro.example/calibration',
     '天文探测器 校准指南', '校准步骤：先归零再读数。', '先归零再读数'),
    ('japanese', '衛星観測 計測 校正 手順', 'https://satellite.example/calibration',
     '衛星観測 計測 校正 手順', '校正の前に基準値を記録する。', '基準値を記録'),
    ('spanish', 'calibración sensor guía', 'https://instrument.example/calibracion',
     'Guía de calibración del sensor', 'Primero registre el valor de referencia.', 'valor de referencia'),
]


def _search_case(monkeypatch, case, good_first):
    label, query, url, title, snippet, fact = case
    good_engine, bad_engine = ('DDG-HTML', 'Bing') if good_first else ('Bing', 'DDG-HTML')
    good = {'url': url, 'title': title, 'snippet': snippet, 'source': good_engine}
    bad = {'url': url,
           'title': 'General administration and navigation documentation for all account settings',
           'snippet': ('Generic help for accounts, teams, profiles and the configuration dashboard; '
                       'browse the complete collection of introductory topics and instructions.'),
           'source': bad_engine}
    discussion = {'url': 'https://discussion.example/' + label,
                  'title': query + ' discussion and index',
                  'snippet': 'A discussion index linking to several pages, without a procedure or measurement.'}
    batches = {good_engine: [good, dict(discussion, source=good_engine)],
               bad_engine: [bad, dict(discussion, source=bad_engine)]}
    original = deepcopy(batches)
    monkeypatch.setattr(orchestrator, 'search_ddg_html', lambda *args: batches['DDG-HTML'])
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: batches['Bing'])
    # Both complete real worker futures in submitted engine order: this avoids a
    # scheduler-dependent test and exercises both evidence arrival orders.
    monkeypatch.setattr(orchestrator, 'as_completed', lambda futures, **kwargs: iter(futures))
    result = perform_web_search(
        query, engines=['DDG-HTML', 'Bing'], max_results=5,
        fetch_pages=False, filter_pages=False, rerank=True, deepen=False,
        config=SearchConfig(search_deadline_secs=5))
    assert batches == original
    return result, good, fact


def test_labeled_listing_quality_measurement(monkeypatch):
    """Report top-1 fact delivery, reciprocal rank, and full listing fidelity."""
    observations = []
    for case in CASES:
        for good_first in (True, False):
            result, good, fact = _search_case(monkeypatch, case, good_first)
            positions = [index for index, row in enumerate(result, 1)
                         if fact in (row.get('snippet') or '')]
            rank = positions[0] if positions else None
            matching = next((row for row in result if row['url'] == good['url']), None)
            exact = bool(matching and matching['title'] == good['title']
                         and matching['snippet'] == good['snippet']
                         and matching['source'] == good['source'])
            observations.append((case[0], 'good-first' if good_first else 'bad-first',
                                 rank, exact))
    total = len(observations)
    top1 = sum(rank == 1 for _, _, rank, _ in observations)
    mrr = sum(1 / rank for _, _, rank, _ in observations if rank) / total
    exact = sum(row_exact for _, _, _, row_exact in observations)
    print('\nlisting-quality:', observations)
    print(f'listing-quality: fact@1={top1}/{total} MRR={mrr:.3f} exact_listing={exact}/{total}')
    assert top1 == total
    assert exact == total


@pytest.mark.parametrize('good_first', [True, False], ids=['good-first', 'bad-first'])
def test_same_url_duplicate_keeps_observed_pair_and_provider(monkeypatch, good_first):
    result, good, fact = _search_case(monkeypatch, CASES[0], good_first)
    answer = next(row for row in result if row['url'] == good['url'])
    assert (answer['title'], answer['snippet'], answer['source']) == (
        good['title'], good['snippet'], good['source'])
    assert answer['relevance_evidence']['provider'] == good['source']
    assert fact in answer['snippet']
    assert set(answer['sources']) == {'DDG-HTML', 'Bing'}
    assert answer['engine_count'] == 2
    breakdown = result._engine_breakdown
    other_engine = 'Bing' if good['source'] == 'DDG-HTML' else 'DDG-HTML'
    assert [row['title'] for row in breakdown[good['source']] if row['url'] == good['url']] == [good['title']]
    assert [row['title'] for row in breakdown[other_engine] if row['url'] == good['url']] == [
        'General administration and navigation documentation for all account settings']


def test_two_partial_listings_do_not_make_a_fabricated_match(monkeypatch):
    query = 'quasar calibration sensor wavelength optics'
    url = 'https://observatory.example/manual'
    first = {'url': url, 'title': 'Quasar observatory instrument operations',
             'snippet': 'Index.', 'source': 'DDG-HTML'}
    second = {'url': url, 'title': 'Manual',
              'snippet': 'Calibration information in the general index.', 'source': 'Bing'}
    monkeypatch.setattr(orchestrator, 'search_ddg_html', lambda *args: [first])
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [second])
    monkeypatch.setattr(orchestrator, 'as_completed', lambda futures, **kwargs: iter(futures))
    result = perform_web_search(query, engines=['DDG-HTML', 'Bing'], fetch_pages=False,
                                filter_pages=False, rerank=False, deepen=False,
                                config=SearchConfig(search_deadline_secs=5))
    assert not result
    candidate, = result._unverified_candidates
    assert candidate['relevance'] == 'weak_match'
    assert (candidate['title'], candidate['snippet'], candidate['source']) == (
        first['title'], first['snippet'], first['source'])


def test_serp_choice_ignores_fetched_body_and_preserves_existing_row_identity():
    from tofu_search.search.candidates import CandidateAccumulator

    query = 'quasar calibration sensor wavelength'
    accumulator = CandidateAccumulator(query, [], fetch_pages=True, max_chars=500)
    first = {'url': 'https://observatory.example/manual', 'title': 'Manual',
             'snippet': 'An index.', 'source': 'Bing',
             'full_content': 'Quasar calibration sensor wavelength specifications.'}
    second = {'url': first['url'], 'title': 'Quasar calibration sensor wavelength',
              'snippet': 'Read the calibration steps.', 'source': 'DDG-HTML'}
    published, = accumulator.add_batch([first], 'Bing')
    accumulator.add_batch([second], 'DDG-HTML')
    assert accumulator.unique_results[0] is published
    assert (published['title'], published['snippet'], published['source']) == (
        second['title'], second['snippet'], second['source'])
    assert published['full_content'] == first['full_content']
    assert set(published['sources']) == {'DDG-HTML', 'Bing'}


def test_unverified_translation_stays_a_candidate_not_a_semantic_rejection(monkeypatch):
    query = 'satellite calibration procedure'
    rows = [
        {'url': 'https://satellite.example/manual', 'title': '衛星の手順',
         'snippet': '較正方法の説明です。', 'source': 'DDG-HTML'},
        {'url': 'https://satellite.example/manual', 'title': 'Guía del instrumento',
         'snippet': 'Descripción de los pasos.', 'source': 'Bing'},
    ]
    monkeypatch.setattr(orchestrator, 'search_ddg_html', lambda *args: [rows[0]])
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args: [rows[1]])
    monkeypatch.setattr(orchestrator, 'as_completed', lambda futures, **kwargs: iter(futures))
    result = perform_web_search(query, engines=['DDG-HTML', 'Bing'], fetch_pages=False,
                                filter_pages=False, rerank=False, deepen=False,
                                config=SearchConfig(search_deadline_secs=5))
    assert not result
    assert len(result._unverified_candidates) == 1
    assert result._unverified_candidates[0]['relevance'] == 'unverified'
    assert set(result._unverified_candidates[0]['sources']) == {'DDG-HTML', 'Bing'}
    assert result._search_diag['reason'] == 'no_usable_evidence'


def test_success_and_engine_failure_still_report_partial_coverage(monkeypatch):
    query = 'quasar calibration sensor'
    row = {'url': 'https://observatory.example/manual', 'title': query,
           'snippet': 'Read the sensor calibration instructions.', 'source': 'DDG-HTML'}
    monkeypatch.setattr(orchestrator, 'search_ddg_html', lambda *args: [row])

    def failed(*args):
        raise OSError('injected engine failure')

    monkeypatch.setattr(orchestrator, 'search_bing', failed)
    monkeypatch.setattr(orchestrator, 'as_completed', lambda futures, **kwargs: iter(futures))
    result = perform_web_search(query, engines=['DDG-HTML', 'Bing'], fetch_pages=False,
                                filter_pages=False, rerank=False, deepen=False,
                                config=SearchConfig(search_deadline_secs=5))
    assert [entry['url'] for entry in result] == [row['url']]
    assert set(result._search_diag['engine_errors']) == {'Bing'}
    assert 'Bing' not in result._search_diag['engine_empty']
