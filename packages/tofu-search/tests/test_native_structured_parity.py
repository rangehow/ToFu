"""Parity tests between Rust structured/BYOK kernels and their Python oracles.

When running on an interpreter that loads ``tofu_search._native`` (Python
3.12.13+), verifies every new Rust kernel matches its Python behavioral oracle
on identical fixtures. On interpreters where ``_native`` is not loaded, still
validates the oracle contracts so the test suite always exercises them.
"""

from __future__ import annotations

import json

import pytest

from tofu_search import _native_kernels as nk

pytestmark = pytest.mark.unit

_OPENALEX_WORK = json.dumps({
    'id': 'https://openalex.org/W2626778328',
    'display_name': 'Attention Is All You Need',
    'publication_year': 2017,
    'cited_by_count': 120000,
    'doi': 'https://doi.org/10.48550/arXiv.1706.03762',
    'open_access': {'oa_url': 'https://arxiv.org/pdf/1706.03762.pdf'},
    'primary_location': {'source': {'display_name': 'NeurIPS'}},
    'authorships': [{'author': {'display_name': 'Ashish Vaswani'}}],
    'abstract_inverted_index': {'All': [2], 'Attention': [0], 'You': [3], 'Is': [1], 'Need.': [4]},
})

_OPENALEX_LIST = json.dumps({'results': [json.loads(_OPENALEX_WORK)]})

_RSS_XML = (
    '<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel>'
    '<item><title><![CDATA[AI &amp; Search]]></title>'
    '<link>https://www.bing.com/news/apiclick.aspx?url=https%3A%2F%2Fexample.com%2Fa</link>'
    '<description>&lt;p&gt;Body &lt;b&gt;text&lt;/b&gt;&lt;/p&gt;</description>'
    '<pubDate>Tue, 01 Dec 2026 10:00:00 GMT</pubDate><source>Wire</source></item>'
    '</channel></rss>'
)

_WIKI_JSON = json.dumps({
    'query': {'pages': {'1': {'title': 'Python', 'extract': 'Python is a language.\n\nHistory.'}}},
})

_SE_Q = json.dumps({
    'items': [{'title': 'Yield &amp; generators?', 'score': 42, 'tags': ['python'],
               'link': 'https://stackoverflow.com/q/1', 'body': '<p>Question body</p>'}],
})
_SE_A = json.dumps({
    'items': [
        {'score': 10, 'is_accepted': False, 'body': '<p>Second answer</p>'},
        {'score': 5, 'is_accepted': True, 'body': '<p>Accepted answer</p>'},
    ],
})

_HN_ITEM = json.dumps({
    'id': 42, 'title': 'Show HN: Rust Search', 'by': 'alice', 'score': 99,
    'url': 'https://example.org', 'children': [{'author': 'bob', 'text': '<p>Nice!</p>'}],
})

_GH_ITEM = json.dumps({
    'title': 'Fix parser', 'state': 'open', 'user': {'login': 'dev'},
    'created_at': '2026-12-01T00:00:00Z', 'html_url': 'https://github.com/a/b/issues/1',
    'labels': [{'name': 'bug'}], 'body': 'Details here.',
})
_GH_COMMENTS = json.dumps([
    {'user': {'login': 'rev'}, 'created_at': '2026-12-01T02:00:00Z', 'body': 'Confirmed.'},
])


def _check_parity(name: str, *args):
    oracle = nk.PYTHON_STRUCTURED_KERNELS[name]
    py_out = oracle(*args)
    if nk.native is not None:
        rust_fn = getattr(nk.native, name)
        assert rust_fn(*args) == py_out, f'Rust/Python mismatch for {name}'
    return py_out


def test_structured_parsers_parity():
    assert _check_parity('reconstruct_openalex_abstract', _OPENALEX_WORK) == 'Attention Is All You Need.'
    md = _check_parity('format_openalex_work', _OPENALEX_WORK)
    assert '## Attention Is All You Need' in md and '**arXiv**: 1706.03762' in md
    works = _check_parity('parse_openalex_works', _OPENALEX_LIST, 5)
    assert len(works) == 1 and works[0]['arxiv_id'] == '1706.03762'
    rss = _check_parity('parse_rss_feed', _RSS_XML, 'Bing News', 5)
    assert len(rss) == 1 and rss[0]['url'] == 'https://example.com/a'
    assert _check_parity('format_wikipedia_extract', _WIKI_JSON, 'https://en.wikipedia.org/wiki/Python')
    assert _check_parity('format_stackexchange_qa', _SE_Q, _SE_A)
    assert _check_parity('format_hn_thread', _HN_ITEM, [])
    assert _check_parity('format_github_item', _GH_ITEM, _GH_COMMENTS, 'issue')


@pytest.mark.parametrize('provider,body', [
    ('tavily', json.dumps({'results': [{
        'title': 'vLLM', 'url': 'https://docs.vllm.ai/', 'content': 'Summary',
        'raw_content': 'Full body', 'published_date': '2026-12-01',
    }]})),
    ('brave_api', json.dumps({'web': {'results': [{
        'title': 'PyO3', 'url': 'https://pyo3.rs/', 'description': 'Bindings',
        'extra_snippets': ['abi3'], 'page_age': '2026-11-20',
    }]}})),
    ('exa', json.dumps({'results': [{
        'title': 'Neural IR', 'url': 'https://arxiv.org/abs/2401.00001',
        'highlights': ['Dense retrieval'], 'publishedDate': '2026-10-01',
    }]})),
    ('serper', json.dumps({'organic': [{
        'title': 'Pricing', 'link': 'https://ai.google.dev/pricing',
        'snippet': 'Per 1M tokens', 'date': '1 day ago',
    }]})),
    ('bocha', json.dumps({'data': {'webPages': {'value': [{
        'name': '销量', 'url': 'https://example.cn/ev', 'snippet': '摘要',
        'summary': '正文内容', 'datePublished': '2026-12-01',
    }]}}})),
])
def test_byok_provider_request_and_response_parity(provider, body):
    req = _check_parity('build_provider_request', provider, 'vLLM pricing', 5, 'week', True, 'sk-test')
    assert req['method'] in ('GET', 'POST')
    rows = _check_parity('parse_provider_response', provider, body, 5)
    assert len(rows) == 1 and rows[0]['source'] == f'API:{provider}'
