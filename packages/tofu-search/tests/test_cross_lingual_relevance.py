"""Cross-language relevance judgments: a translated page that names the
requested subject must remain deliverable evidence.

The fixtures are synthetic labeled pages, not live retrieval or a claim that a
lexical miss proves absence. Every test is offline: engines and page fetching
are replaced, and the shared conftest rejects unmocked HTTPX traffic.
"""

import json
from pathlib import Path

import pytest

from tofu_search import SearchConfig, perform_web_search
from tofu_search.search import orchestrator
from tofu_search.search.quality import annotate_relevance, classify_relevance, is_established_evidence

pytestmark = pytest.mark.unit

_FIXTURE = Path(__file__).resolve().parent / 'fixtures' / 'cross_lingual_relevance.json'
URL = 'https://fixture.example/page'

SAMPLES = json.loads(_FIXTURE.read_text(encoding='utf-8'))['samples']


def _row(sample):
    return {'url': URL, 'title': sample['title'], 'snippet': sample['snippet'],
            'source': 'Bing'}


def _observed_row(sample):
    return dict(_row(sample), full_content=sample['body'])


def _offline_search(monkeypatch, sample):
    """Run the real pipeline with one fixed row; the recall floor always fetches it."""
    engines = ('search_bing', 'search_ddg_html', 'search_brave', 'search_ddg_api',
               'search_searxng', 'search_marginalia', 'search_via_browser')
    for name in engines:
        monkeypatch.setattr(orchestrator, name, lambda *args, **kwargs: [])
    row = _row(sample)
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args, **kwargs: [dict(row)])
    monkeypatch.setattr(orchestrator, 'fetch_page_content',
                        lambda *args, **kwargs: sample['body'])
    config = SearchConfig(search_deadline_secs=5, proxy_url='', proxy_dual_attempt=False)
    return perform_web_search(
        sample['query'], engines=['Bing'], fetch_pages=True, filter_pages=False,
        rerank=False, deepen=False, config=config)


@pytest.mark.parametrize('sample', SAMPLES, ids=[s['id'] for s in SAMPLES])
def test_cross_lingual_delivery_matches_label(monkeypatch, sample):
    result = _offline_search(monkeypatch, sample)
    delivered = [row['url'] for row in result]
    if sample['expected_relevant']:
        assert delivered == [URL]
        assert URL not in [row['url'] for row in result._unverified_candidates]
    else:
        assert URL not in delivered
        assert not any(row.get('relevance') == 'lexical_match'
                       for row in result._unverified_candidates)


@pytest.mark.parametrize('sample', [s for s in SAMPLES
                                      if s.get('identifier') and s['expected_relevant']],
                         ids=[s['id'] for s in SAMPLES
                              if s.get('identifier') and s['expected_relevant']])
def test_matching_identifier_is_observed_in_the_translated_body(sample):
    evidence = classify_relevance(_observed_row(sample), sample['query'])
    assert sample['identifier'] in evidence['sources']['body']['matched_subjects']
    assert evidence['cross_language'] is sample.get('expect_cross_language', False)


@pytest.mark.parametrize('sample', [s for s in SAMPLES if s['expected_relevant']],
                         ids=[s['id'] for s in SAMPLES if s['expected_relevant']])
def test_relevant_cross_lingual_page_is_established_evidence(sample):
    row = _observed_row(sample)
    annotate_relevance(row, sample['query'])
    assert is_established_evidence(row)


def test_same_han_and_kana_scripts_are_cross_language():
    row = {'url': URL, 'title': '拡散モデルの高速サンプリング',
           'snippet': '拡散モデルのサンプリングを高速化する手法。',
           'full_content': '拡散モデルは反復的なノイズ除去によって画像を生成する。高速サンプラーはステップ数を削減する。',
           'source': 'Bing'}
    evidence = classify_relevance(row, '扩散模型 采样 加速')
    assert evidence['cross_language'] is True
    assert evidence['sources']['body']['matched_terms'] == []
    annotate_relevance(row, '扩散模型 采样 加速')
    assert is_established_evidence(row)


def test_identifier_in_page_links_is_not_body_evidence():
    row = {'url': URL, 'title': 'Garden tomatoes',
           'snippet': 'Planting and harvesting tomatoes.',
           'full_content': 'Tomatoes need sun and water. Gardening notes only.\n'
                           '--- Page Links ---\n- vLLM (https://fixture.example/vllm)',
           'source': 'Bing'}
    annotate_relevance(row, 'vLLM 推理加速原理')
    assert row['relevance'] != 'lexical_match'
    assert not is_established_evidence(row)


def test_quoted_subject_translation_stays_a_candidate():
    row = {'url': URL, 'title': '人工智能标准', 'snippet': '人工智能国家标准与指南。',
           'full_content': '人工智能标准和国家指南提供人工智能系统的规范。' * 3,
           'source': 'Bing'}
    annotate_relevance(row, '"artificial intelligence" standard')
    assert row['relevance'] != 'lexical_match'
    assert not is_established_evidence(row)
