"""Rerank survives a native extension older than the Python sources.

The extension ships separately, so a source upgrade can run against an older
``_native.abi3.so`` that lacks newly added kernels. Those wrappers must fall
back to the same-name ``PYTHON_KERNELS`` body, warn once per missing method,
and keep calling native methods that do exist.
"""

from __future__ import annotations

import importlib.util
import logging
import uuid
from collections import Counter
from pathlib import Path

import pytest

from tofu_search import _native_kernels
from tofu_search.search import rerank as rerank_module

pytestmark = pytest.mark.unit

_RERANK_PATH = Path(rerank_module.__file__)
_NEW_NATIVE = (
    'build_doc_text',
    'build_scoring_texts',
    'domain_key',
    'diversify_by_entity',
    'diversify_by_domain',
)
_LONG_BODY = ('filler text ' * 900) + ' quasar latency caching evidence ' + ('tail ' * 1000)


def _load_rerank(monkeypatch, native, tag: str):
    """Load this source file with a chosen native facade."""
    monkeypatch.setattr(_native_kernels, 'native', native)
    name = f'tofu_search.search._rerank_under_test_{tag}_{uuid.uuid4().hex}'
    spec = importlib.util.spec_from_file_location(name, _RERANK_PATH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class _OldNative:
    """The shipped 2026-11-29 extension: only bm25_scores exists from rerank."""

    def bm25_scores(self, query_terms, doc_texts):
        return rerank_module.PYTHON_KERNELS['_bm25_scores'](query_terms, doc_texts)


class _NoKernels:
    pass


class _SpyNative:
    """Counts every native call; returns deterministic values of its own."""

    def __init__(self):
        self.calls = Counter()

    def bm25_scores(self, query_terms, doc_texts):
        self.calls['bm25_scores'] += 1
        return [float(len(doc_texts) - index) for index in range(len(doc_texts))]

    def build_doc_text(self, full_content, title, snippet, query):
        self.calls['build_doc_text'] += 1
        return f'{title or ""} {snippet or ""}'

    def build_scoring_texts(self, query, rows):
        self.calls['build_scoring_texts'] += 1
        return [f'{title or ""}\n{snippet or ""}' for _full, title, snippet in rows]

    def domain_key(self, url):
        self.calls['domain_key'] += 1
        return 'example.com'

    def diversify_by_entity(self, query, scores, urls, top_k):
        self.calls['diversify_by_entity'] += 1
        return False, list(range(min(top_k, len(scores))))

    def diversify_by_domain(self, query, scores, urls, top_k, max_per_domain):
        self.calls['diversify_by_domain'] += 1
        return list(range(min(top_k, len(scores))))


def _rows():
    return [
        {'url': 'https://docs.rs/serde/latest/serde/',
         'title': 'serde - Rust', 'snippet': 'Serialization framework for Rust'},
        {'url': 'https://blog.example.com/quasar-latency',
         'title': 'Quasar latency caching', 'snippet': 'Quasar latency caching for event loops'},
        {'url': 'https://example.com/quasar',
         'title': 'Quasar overview', 'snippet': 'Quasar event loop overview'},
        {'url': 'https://www.cloudflare.com/compare',
         'title': 'Cloudflare compare', 'snippet': 'Cloudflare Fastly AWS CloudFront pricing',
         'rrf_score': 0.25, 'engine_count': 2},
        {'url': 'https://www.fastly.com/pricing',
         'title': 'Fastly pricing', 'snippet': 'Fastly free tier limits',
         'engine_count': 3},
        {'url': 'https://example.org/zhongwen',
         'title': '中文 搜索引擎 测试', 'snippet': '中文 搜索 引擎 测试 页面'},
        {'url': 'https://example.net/long-body',
         'title': 'Long body', 'snippet': 'long body', 'full_content': _LONG_BODY},
        {'url': 'https://example.info/unrelated',
         'title': 'Unrelated', 'snippet': 'nothing relevant here'},
        {'url': 'https://kubernetes.io/docs/concepts/security/pod-security-admission/',
         'title': 'Pod Security Admission', 'snippet': 'Kubernetes pod security admission'},
        {'url': 'https://doc.rust-lang.org/book/ch04-00-understanding-ownership.html',
         'title': 'Understanding Ownership', 'snippet': 'Rust ownership borrow checker'},
    ]


_QUERIES = [
    'python asyncio event loop',
    '中文 搜索引擎 测试',
    'site:docs.rs serde',
    '!!! ???',
    'BÜCHER buch',
    'cloudflare fastly aws cloudfront pricing',
    'kubernetes pod security admission',
    '',
    'long body quasar latency',
    'rust ownership borrow checker site:doc.rust-lang.org',
]


def _ids(rows):
    return [id(row) for row in rows]


@pytest.mark.parametrize('query', _QUERIES)
def test_missing_newer_native_kernels_match_pure_python(query, monkeypatch):
    pure = _load_rerank(monkeypatch, None, 'pure')
    old = _load_rerank(monkeypatch, _OldNative(), 'old')
    assert not hasattr(old._native, 'build_doc_text')
    rows = _rows()
    scores = [0.9, 0.8, 0.7, 0.6, 0.5, 0.4, 0.3, 0.2, 0.1, 0.05]

    expected = pure.rerank_by_bm25(query, rows, 4)
    actual = old.rerank_by_bm25(query, rows, 4)
    assert _ids(actual) == _ids(expected)

    expected_scores = pure.rerank_by_scores(query, rows, 4, scores)
    actual_scores = old.rerank_by_scores(query, rows, 4, scores)
    assert _ids(actual_scores) == _ids(expected_scores)

    assert old.build_scoring_texts(query, rows) == pure.build_scoring_texts(query, rows)


def test_extension_without_any_rerank_kernel_still_ranks(monkeypatch, caplog):
    module = _load_rerank(monkeypatch, _NoKernels(), 'empty')
    caplog.set_level(logging.WARNING)
    ranked = module.rerank_by_bm25('quasar latency', _rows(), 3)
    assert ranked
    messages = [record.getMessage() for record in caplog.records
                if record.levelno == logging.WARNING
                and '[Rerank] native kernel' in record.getMessage()]
    assert any('bm25_scores' in message for message in messages)


def test_present_native_kernels_stay_native(monkeypatch, caplog):
    caplog.set_level(logging.WARNING)
    spy = _SpyNative()
    module = _load_rerank(monkeypatch, spy, 'spy')
    fallbacks = Counter()
    for name, function in list(module.PYTHON_KERNELS.items()):
        def counted(*args, __name=name, __function=function, **kwargs):
            fallbacks[__name] += 1
            return __function(*args, **kwargs)
        module.PYTHON_KERNELS[name] = counted

    rows = _rows()
    module.rerank_by_bm25('python asyncio event loop', rows, 2)
    assert spy.calls['bm25_scores'] == 1
    assert spy.calls['build_doc_text'] == len(rows)
    assert spy.calls['diversify_by_entity'] == 1

    module.build_scoring_texts('python asyncio event loop', rows)
    module._domain_key('https://example.com/x')
    scored = [(1.0, 0, rows[0]), (0.5, 1, rows[1])]
    module._diversify_by_domain('python asyncio event loop', scored, 2)
    assert spy.calls['build_scoring_texts'] == 1
    assert spy.calls['domain_key'] == 1
    assert spy.calls['diversify_by_domain'] == 1

    assert fallbacks == Counter()
    assert not [record for record in caplog.records
                if record.levelno == logging.WARNING
                and '[Rerank] native kernel' in record.getMessage()]


def test_missing_native_kernels_warn_once_without_payload(monkeypatch, caplog):
    module = _load_rerank(monkeypatch, _OldNative(), 'warn')
    caplog.set_level(logging.WARNING)
    rows = _rows()
    query = 'zzuniquetoken 中文'
    url = 'https://unique-warning-host.example/secret?q=zzuniqueurl'
    scored = [(1.0, 0, rows[0]), (0.5, 1, rows[1])]
    for _ in range(3):
        module.rerank_by_bm25(query, rows, 3)
        module.build_scoring_texts(query, rows)
        module._domain_key(url)
        module._diversify_by_entity(query, scored, 2)
        module._diversify_by_domain(query, scored, 2)

    messages = [record.getMessage() for record in caplog.records
                if record.levelno == logging.WARNING
                and '[Rerank] native kernel' in record.getMessage()]
    assert len(messages) == len(_NEW_NATIVE)
    for name in _NEW_NATIVE:
        matching = [message for message in messages if name in message]
        assert len(matching) == 1, (name, messages)
    joined = '\n'.join(messages)
    assert 'zzuniquetoken' not in joined
    assert 'unique-warning-host' not in joined
    assert '中文' not in joined
