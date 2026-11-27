"""Offline, labelled checks of quoted-query SERP admission and tool output.

The labels are synthetic test judgments, not live recall or source verification.
The measurement distinguishes gate admission from established lexical evidence.
"""

import json
from copy import deepcopy

import pytest

from tofu_search import SearchConfig, perform_web_search
from tofu_search.search import orchestrator
from tofu_search.search.format import format_search_for_tool_response

pytestmark = pytest.mark.unit


def row(title, snippet='', url='https://sources.example/article'):
    return {'title': title, 'snippet': snippet, 'url': url, 'source': 'Bing'}


# Each judgment concerns the page topic, not whether a snippet proves the
# query's exact literal occurred. None of these synthetic labels is runtime data.
RELEVANT = [
    ('"artificial intelligence" standard',
     row('人工智能标准', '人工智能国家标准与指南', 'https://standards.example/znrg')),
    ('"renewable energy" regulations',
     row('Normes des énergies renouvelables', 'Réglementation et directives')),
    ('"machine learning" overview',
     row('Aprendizaje automático', 'Introducción y guía de aprendizaje automático')),
    ('"renewable energy" regulations',
     row('Clean power guidelines', 'Rules for sustainable electricity')),
    ('"energía renovable" legislación',
     row('Renewable power laws', 'Rules for clean energy')),
    ('"state-of-the-art machine learning" overview',
     row('Avances recientes en aprendizaje automático', 'Introducción general')),
    ('"real-time machine translation" overview',
     row('Interpretação automática simultânea', 'Uma visão geral')),
]

UNRELATED = [
    ('wxclawbot-cli GitHub WeChat ClawBot',
     row('福冈市旅游指南', '福冈的交通、景点与美食推荐', 'https://travel.example/fukuoka')),
    ('"wxclawbot-cli" GitHub',
     row('福冈市旅游指南', '福冈的交通、景点与美食推荐', 'https://travel.example/fukuoka')),
    ('"S5M2" firmware', row('Holiday guide', 'Local food and sightseeing')),
    ('"C++" atomics', row('C# atomics', 'C# atomic operations')),
    ('"https://docs.example/manual/product"', row('Holiday guide', 'Travel tips')),
    ('"S5M2 firmware manual"', row('Holiday guide', 'Travel tips')),
    ('"WeChat ClawBot"', row('福冈市旅游指南', '福冈的交通、景点与美食推荐')),
    # A zero-overlap unrelated page and a translation are indistinguishable
    # without semantic evidence: retain this only as an unverified candidate.
    ('"artificial intelligence" standard', row('Garden tomatoes', 'Planting and harvesting')),
]


def search(monkeypatch, query, rows):
    supplied = deepcopy(rows)
    calls = []

    def bing(q, *args, **kwargs):
        calls.append(q)
        return deepcopy(supplied)

    monkeypatch.setattr(orchestrator, 'search_bing', bing)
    result = perform_web_search(
        query, engines=['Bing'], fetch_pages=False, filter_pages=False,
        rerank=False, deepen=False, config=SearchConfig(search_deadline_secs=5))
    assert calls == [query]  # operators and quoted literals reach the provider unchanged
    assert rows == supplied
    return result


def batch_rejected(result):
    return 'Bing' in result._search_diag['unrelated_serps']


def test_synthetic_before_after_gate_and_established_evidence_counts(monkeypatch):
    """Print reproducible counts before assertions, including a cautious tradeoff."""
    metrics = {}
    for label, cases in (('relevant', RELEVANT), ('unrelated', UNRELATED)):
        runs = [search(monkeypatch, query, [candidate]) for query, candidate in cases]
        metrics[label] = {
            'total': len(runs),
            'batch_rejected': sum(batch_rejected(result) for result in runs),
            'gate_admitted': sum(not batch_rejected(result) for result in runs),
            'primary_lexical': sum(any(r['relevance'] == 'lexical_match' for r in result)
                                   for result in runs),
            'unverified_candidate': sum(bool(result._unverified_candidates) for result in runs),
        }
    print('SYNTHETIC_SERP_METRICS=' + json.dumps(metrics, sort_keys=True))
    assert metrics['relevant'] == {
        'total': 7, 'batch_rejected': 0, 'gate_admitted': 7,
        'primary_lexical': 0, 'unverified_candidate': 7,
    }
    assert metrics['unrelated'] == {
        'total': 8, 'batch_rejected': 7, 'gate_admitted': 1,
        'primary_lexical': 0, 'unverified_candidate': 1,
    }


@pytest.mark.parametrize('query,candidate', RELEVANT)
def test_natural_language_translation_or_paraphrase_is_unverified_not_discarded(
        monkeypatch, query, candidate):
    result = search(monkeypatch, query, [candidate])
    assert not batch_rejected(result)
    assert not result  # no fabricated exact match or established evidence
    assert result._search_diag['reason'] == 'no_usable_evidence'
    assert result._search_diag['unverified_count'] == 1
    assert result._unverified_candidates[0]['relevance'] in ('unverified', 'weak_match')
    assert not result._unverified_candidates[0]['relevance_evidence']['sources']['serp']['matched_subjects']
    rendered = format_search_for_tool_response(result, query=query)
    assert candidate['url'] in rendered
    assert 'not evidence of relevance or absence' in rendered


def test_technical_mixed_batch_does_not_promote_unrelated_cross_script_body(monkeypatch):
    query = 'wxclawbot-cli GitHub WeChat ClawBot'
    useful = row('wxclawbot-cli WeChat ClawBot', 'Project documentation',
                 'https://project.example/manual')
    travel = row('福冈市旅游指南', '福冈的交通、景点与美食推荐',
                 'https://travel.example/fukuoka')
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *a, **kw: [dict(useful), dict(travel)])
    monkeypatch.setattr(orchestrator, 'fetch_page_content', lambda url, **kw: (
        'wxclawbot-cli WeChat ClawBot installation and usage. ' * 5
        if url == useful['url'] else '福冈景点、酒店、美食和交通旅游介绍。' * 10))
    result = perform_web_search(query, engines=['Bing'], fetch_pages=True,
        filter_pages=False, rerank=False, deepen=False, config=SearchConfig(search_deadline_secs=5))
    assert not batch_rejected(result)  # useful row correctly keeps the whole batch
    assert [r['url'] for r in result] == [useful['url']]
    assert [r['url'] for r in result._unverified_candidates] == [travel['url']]
    assert result._unverified_candidates[0]['relevance'] == 'unverified'
    assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)


def test_default_recovery_does_not_promote_unrelated_cross_script_body(monkeypatch):
    query = 'wxclawbot-cli GitHub WeChat ClawBot'
    travel = row('福冈市旅游指南', '福冈的交通、景点与美食推荐',
                 'https://travel.example/fukuoka')
    calls = []

    def ddg(*args, **kwargs):
        calls.append('ddg')
        return [] if len(calls) == 1 else [dict(travel)]

    monkeypatch.setattr(orchestrator, 'search_bing', lambda *a, **kw: [dict(travel)])
    monkeypatch.setattr(orchestrator, 'search_ddg_html', ddg)
    for name in ('search_brave', 'search_ddg_api', 'search_searxng',
                 'search_marginalia', 'search_via_browser'):
        monkeypatch.setattr(orchestrator, name, lambda *a, **kw: [])
    monkeypatch.setattr(orchestrator.time, 'sleep', lambda *a: None)
    monkeypatch.setattr(orchestrator, 'fetch_page_content',
                        lambda *a, **kw: '福冈景点、酒店、美食和交通旅游介绍。' * 10)
    result = perform_web_search(query, fetch_pages=True, filter_pages=False,
        rerank=False, deepen=False, config=SearchConfig(search_deadline_secs=45))
    assert len(calls) == 2 and not result
    assert result._search_diag['usable_count'] == 0
    for candidate in result._unverified_candidates:
        assert candidate['relevance'] == 'unverified'
        assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)


@pytest.mark.xfail(strict=True, reason='SERP gate can reject before a hidden identifier can be fetched')
@pytest.mark.parametrize('query,candidate,body', [
    ('wxclawbot-cli GitHub WeChat ClawBot',
     row('微信机器人命令行安装指南', '命令行安装和配置', 'https://guide.example/install'),
     'wxclawbot-cli WeChat ClawBot setup and installation. ' * 10),
    ('"S5M2" firmware', row('相机固件安装指南', '固件说明', 'https://guide.example/camera'),
     'S5M2 Firmware installation instructions. ' * 10),
    ('C++ atomics', row('原子操作教程', '并发操作指南', 'https://guide.example/atomics'),
     'C++ atomics in the standard library. ' * 10),
])
def test_relevant_identifier_hidden_until_fetch_is_not_preemptively_rejected(
        monkeypatch, query, candidate, body):
    """Known recall gap, not a specification that the false rejection is correct."""
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *a, **kw: [dict(candidate)])
    fetched = []
    monkeypatch.setattr(orchestrator, 'fetch_page_content',
                        lambda url, **kw: fetched.append(url) or body)
    result = perform_web_search(query, engines=['Bing'], fetch_pages=True,
        filter_pages=False, rerank=False, deepen=False, config=SearchConfig(search_deadline_secs=5))
    assert fetched == [candidate['url']]
    assert [r['url'] for r in result] == [candidate['url']]


def test_fetched_translation_remains_candidate_not_usable_evidence(monkeypatch):
    query, candidate = RELEVANT[0]
    body = '人工智能标准和国家指南提供人工智能系统的规范。' * 10
    monkeypatch.setattr(orchestrator, 'search_bing', lambda *args, **kwargs: [dict(candidate)])
    monkeypatch.setattr(orchestrator, 'fetch_page_content', lambda *args, **kwargs: body)
    result = perform_web_search(
        query, engines=['Bing'], fetch_pages=True, filter_pages=False,
        rerank=False, deepen=False, config=SearchConfig(search_deadline_secs=5))
    assert not batch_rejected(result)
    assert not result and result._search_diag['usable_count'] == 0
    assert result._search_diag['unverified_count'] == 1
    retained = result._unverified_candidates[0]
    assert retained['full_content'] == body and retained['relevance'] == 'unverified'
    assert retained['relevance_evidence']['cross_language']
    assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)


def test_unrelated_page_with_no_evidence_is_not_mislabeled_verified(monkeypatch):
    query, candidate = UNRELATED[-1]
    result = search(monkeypatch, query, [candidate])
    assert not batch_rejected(result)
    assert not result and result._unverified_candidates[0]['relevance'] == 'unverified'
    assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)


@pytest.mark.parametrize('query,candidate', UNRELATED[:-1])
def test_distinctive_technical_subject_or_absolute_url_rejects_unrelated_serp(
        monkeypatch, query, candidate):
    result = search(monkeypatch, query, [candidate])
    assert not result and not result._unverified_candidates
    assert batch_rejected(result)
    assert result._search_diag['reason'] == 'unrelated_serp'


def test_quoted_exact_literal_evidence_remains_distinct_from_partial_match(monkeypatch):
    query = '"renewable energy" regulations'
    exact = row('Renewable energy regulations', 'Official regulations', 'https://sources.example/exact')
    partial = row('Renewable news', 'News bulletin', 'https://sources.example/partial')
    result = search(monkeypatch, query, [exact, partial])
    assert [r['url'] for r in result] == [exact['url']]
    assert 'renewable energy' in result[0]['relevance_evidence']['sources']['serp']['matched_subjects']
    uncertain = result._unverified_candidates[0]
    assert uncertain['url'] == partial['url'] and uncertain['relevance'] == 'weak_match'
    assert 'renewable energy' not in uncertain['relevance_evidence']['sources']['serp']['matched_subjects']
    assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)


def test_quote_terms_in_wrong_order_are_not_exact_or_established(monkeypatch):
    query = '"renewable energy" regulations'
    candidate = row('Energy renewable regulations', 'Regulations concerning energy renewable')
    result = search(monkeypatch, query, [candidate])
    assert not batch_rejected(result)
    assert not result and result._search_diag['usable_count'] == 0
    uncertain = result._unverified_candidates[0]
    assert uncertain['relevance'] == 'weak_match'
    assert 'renewable energy' not in uncertain['relevance_evidence']['sources']['serp']['matched_subjects']
    assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)


def test_or_alternative_and_retrieval_operators_are_not_false_identifiers(monkeypatch):
    query = '"artificial intelligence" OR medicine -site:bad-domain.example filetype:pdf'
    candidate = row('Medicine', 'Medical research', 'https://sources.example/medicine')
    result = search(monkeypatch, query, [candidate])
    assert not batch_rejected(result)
    assert [r['url'] for r in result] == [candidate['url']]
    assert not result[0]['relevance_evidence']['sources']['serp']['matched_subjects']


def test_site_path_scope_still_applies_before_candidate_delivery(monkeypatch):
    query = 'site:standards.example/docs "artificial intelligence" standard'
    right = row('人工智能标准', '人工智能国家标准与指南', 'https://standards.example/docs/znrg')
    wrong = row('人工智能标准', '人工智能国家标准与指南', 'https://standards.example.evil/docs/znrg')
    result = search(monkeypatch, query, [right, wrong])
    assert not batch_rejected(result) and not result
    assert result._search_diag['constraint_rejected'] == 1
    assert [r['url'] for r in result._unverified_candidates] == [right['url']]
    rendered = format_search_for_tool_response(result, query=query)
    assert right['url'] in rendered and wrong['url'] not in rendered


@pytest.mark.parametrize('query', [
    '"alpha OR beta" site:standards.example/docs',
    'site:standards.example/docs "alpha OR beta"',
])
def test_or_inside_quoted_subject_does_not_disable_global_site_scope(monkeypatch, query):
    right = row('alpha OR beta reference', 'alpha OR beta guide', 'https://standards.example/docs/a')
    wrong = row('alpha OR beta reference', 'alpha OR beta guide', 'https://other.example/docs/a')
    result = search(monkeypatch, query, [right, wrong])
    assert [r['url'] for r in result] == [right['url']]
    assert result._search_diag['constraint_rejected'] == 1
    assert result._search_diag['site_constraints'] == ['standards.example/docs']


def test_alternative_without_identifier_does_not_inherit_another_branches_identifier(monkeypatch):
    query = '"machine learning" OR S5M2'
    candidate = row('Aprendizaje automático', 'Introducción general')
    result = search(monkeypatch, query, [candidate])
    assert not batch_rejected(result) and not result
    assert result._search_diag['unverified_count'] == 1
    assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)


def test_distinctive_identifiers_in_both_alternatives_still_reject_noise(monkeypatch):
    query = 'wxclawbot-cli OR S5M2'
    result = search(monkeypatch, query, [row('福冈市旅游指南', '福冈的交通与美食')])
    assert batch_rejected(result) and not result


@pytest.mark.parametrize('query', ['C++ atomics', 'C# atomics'])
def test_unquoted_symbolic_language_does_not_admit_other_language(monkeypatch, query):
    other = 'C#' if query.startswith('C++') else 'C++'
    result = search(monkeypatch, query, [row(f'{other} atomics', f'{other} atomic operations')])
    assert not result and batch_rejected(result)
    assert result._search_diag['reason'] == 'unrelated_serp'


@pytest.mark.parametrize('query', [
    'https://docs.example/manual/product',
    '/manual/product',
])
def test_unquoted_structured_url_or_absolute_path_rejects_unrelated_batch(monkeypatch, query):
    result = search(monkeypatch, query, [row('Holiday guide', 'Local sightseeing')])
    assert not result and batch_rejected(result)
    assert result._search_diag['reason'] == 'unrelated_serp'


def test_identifier_in_url_keeps_batch_but_does_not_verify_relevance(monkeypatch):
    query = '"https://docs.example/manual/product"'
    candidate = row('Welcome', 'Start here', 'https://docs.example/manual/product')
    result = search(monkeypatch, query, [candidate])
    assert not batch_rejected(result)
    assert not result and result._unverified_candidates[0]['relevance'] != 'lexical_match'
    assert 'not evidence of relevance or absence' in format_search_for_tool_response(result, query=query)
