"""Native kernels are bit-identical to their Python oracles.

``tofu_search._native`` (Rust, ``rust/``) replaces the CPU-bound text kernels
when installed. Every replaced public name keeps its Python body in the owning
module's ``PYTHON_KERNELS``; this suite runs both over a corpus and seeded
random text designed to reach Unicode class, case-mapping, normalization,
notation, chunking and scoring edges. Skipped when the extension is absent (a
pure build or a source checkout); the native evidence run installs it.
"""

from __future__ import annotations

import contextlib
import random
from pathlib import Path

import pytest

from tofu_search import _native_kernels, lexical, passages
from tofu_search.search import authority, dedup, rerank

native = _native_kernels.native
pytestmark = [pytest.mark.unit,
              pytest.mark.skipif(native is None, reason='native extension not built')]

_FIXTURES = Path(__file__).resolve().parent / 'fixtures'

_ALPHABET = (
    'abcdefghijklmnopqrstuvwxyz ABCDEFGHIJKLMNOPQRSTUVWXYZ 0123456789 '
    '_-+#()*/^!.,:;"\'?[]{}<>@$%&=~`|\\ \t\n\n\r\x0b\x0c\x1c\xa0\u2003\u3000'
    'ÀÉÎõüßẞſİıΣσςΟΔΩωθΘ ﬁﬂ①²³½ⅫＡＢＣ１２３ｶﾞ'
    '中文搜索引擎测试日本語のテキスト・カタカナ한국어텍스트゠'
    'हिन्दी ा ि ् русский текст العربية ‍ \u200b\u0301e\u0301'
    '\U0001F600\U00020000\U0002A700'
)

_PHRASES = [
    'O(n log n)', 'o( n + 1 )', 'Θ(n^2)', 'ω (1)', 'O(', 'C++ and C#', 'c#_x', 'f#a',
    'counter++', 'x++y', 'site:docs.rs', '-site:x.com', '"exact phrase"', 'intitle:"a b"',
    '+"plus quoted"', 'foo:"bar baz"', '(OR)', 'AND', 'NOT', 'ſite:x', 'İnurl:y',
    'LANGUAGE:en', '"unterminated', 'ΟΔΟΣ', 'Straße', 'rust 1.80 release',
    '--- Page Links ---', 'https://example.com/a?utm_source=x', 'GPT-4o', 'RFC 9110',
]


def _random_text(rng: random.Random, length: int) -> str:
    parts = []
    while sum(map(len, parts)) < length:
        if rng.random() < 0.3:
            parts.append(rng.choice(_PHRASES))
        else:
            parts.append(''.join(rng.choice(_ALPHABET) for _ in range(rng.randint(1, 12))))
        parts.append(rng.choice([' ', ' ', '\n', '\n\n', '\n \n\n', '. ']))
    return ''.join(parts)


def _corpus() -> list[str]:
    rng = random.Random(20261118)
    texts = list(_PHRASES) + ['', ' ', '\n\n', 'a', '中', '中文', '中文字']
    texts += [_random_text(rng, rng.choice([20, 80, 400, 3000])) for _ in range(250)]
    for path in sorted(_FIXTURES.rglob('*')):
        if path.is_file() and path.suffix in {'.html', '.txt', '.md', '.json'}:
            texts.append(path.read_text(encoding='utf-8', errors='replace')[:60_000])
    return texts


CORPUS = _corpus()
QUERIES = ['O(n log n) sort', 'C++ templates', 'rust site:docs.rs "async trait"', '中文 搜索',
           'Σ ΟΔΟΣ', 'straße', '', 'the', 'GPT-4o release -rumor', 'intitle:x 1.80',
           'lorem ipsum', 'example', 'テキスト', 'текст', 'counter++ c#']


@contextlib.contextmanager
def _python_oracle():
    """Run the oracles with every kernel they call also pure Python."""
    with pytest.MonkeyPatch.context() as patch:
        for module in (lexical, passages, authority, rerank):
            for name, function in module.PYTHON_KERNELS.items():
                patch.setattr(module, name, function)
        patch.setattr(passages, 'tokenize', lexical.PYTHON_KERNELS['tokenize'])
        patch.setattr(passages, 'query_subject', lexical.PYTHON_KERNELS['query_subject'])
        patch.setattr(rerank, '_tokenize', lexical.PYTHON_KERNELS['tokenize'])
        patch.setattr(rerank, 'query_subject', lexical.PYTHON_KERNELS['query_subject'])
        patch.setattr(rerank, 'select_relevant_passages',
                      passages.PYTHON_KERNELS['select_relevant_passages'])
        yield


def test_unicode_tables_match_this_interpreter():
    import unicodedata
    assert native.UNIDATA_VERSION == unicodedata.unidata_version


@pytest.mark.parametrize('name', ['tokenize', 'matching_text', 'query_subject', 'subject_terms'])
def test_lexical_kernels(name):
    oracle = lexical.PYTHON_KERNELS[name]
    kernel = getattr(native, name)
    assert getattr(lexical, name) is kernel
    with _python_oracle():
        for text in CORPUS + QUERIES:
            assert kernel(text) == oracle(text), text[:200]
    assert kernel(None) == oracle(None)


def test_lexical_random_unicode_codepoints():
    rng = random.Random(7)
    with _python_oracle():
        for _ in range(400):
            text = ''.join(chr(rng.choice([rng.randint(0x20, 0x2FF), rng.randint(0x300, 0xFFFF),
                                           rng.randint(0x10000, 0x10FFFF)]))
                           for _ in range(rng.randint(1, 40)))
            text = text.encode('utf-8', 'replace').decode('utf-8', 'replace')
            if any(0xD800 <= ord(c) <= 0xDFFF for c in text):
                continue
            for name in ('tokenize', 'matching_text', 'query_subject'):
                assert getattr(native, name)(text) == lexical.PYTHON_KERNELS[name](text), text


@pytest.mark.parametrize('max_chars', [0, 1, 10, 25, 120, 400, 1_500, 7_999])
def test_select_relevant_passages(max_chars):
    oracle = passages.PYTHON_KERNELS['select_relevant_passages']
    assert passages.select_relevant_passages is native.select_relevant_passages
    rng = random.Random(max_chars)
    with _python_oracle():
        for text in CORPUS:
            query = rng.choice(QUERIES)
            options = {'chunk_chars': rng.choice([1, 80, 200, 1_200]),
                       'include_lead': rng.random() < 0.4,
                       'fallback_edges': rng.random() < 0.4}
            expected = oracle(text, query, max_chars, **options)
            assert native.select_relevant_passages(text, query, max_chars, **options) == expected, (
                text[:120], query, options)


def test_dedup_shingles_and_decisions():
    with _python_oracle():
        for text in CORPUS:
            assert native.text_shingles(text) == dedup.PYTHON_KERNELS['_text_to_shingles'](text)
            assert native.full_text_shingles(text) == dedup.PYTHON_KERNELS['_full_text_shingles'](text)
        rng = random.Random(3)
        for threshold in (0.0, 0.2, 0.45, 0.78, 1.0):
            texts = [rng.choice(CORPUS)[:rng.randint(0, 500)] for _ in range(60)]
            texts += texts[:20]
            for name in ('_group_indices', '_full_content_duplicates'):
                assert getattr(dedup, name)(texts, threshold) == dedup.PYTHON_KERNELS[name](
                    texts, threshold)
        # Long bodies take the head/tail window; edited mirrors straddle the
        # threshold so both decisions are exercised.
        bodies = [_random_text(rng, 40_000) for _ in range(4)]
        long_texts = []
        for body in bodies:
            long_texts += [body, body[:20_000] + 'edited ' * 300 + body[20_000:],
                           body[: len(body) // 2] + _random_text(rng, 20_000)]
        for text in long_texts:
            assert native.full_text_shingles(text) == dedup.PYTHON_KERNELS[
                '_full_text_shingles'](text)
        for threshold in (0.3, 0.78, 0.95):
            expected = dedup.PYTHON_KERNELS['_full_content_duplicates'](long_texts, threshold)
            assert native.full_content_duplicates(long_texts, threshold) == expected
        assert any(d is not None for d in native.full_content_duplicates(long_texts, 0.3))


def test_bm25_scores_are_bit_identical():
    rng = random.Random(11)
    with _python_oracle():
        for query in QUERIES:
            terms = list(set(lexical.PYTHON_KERNELS['tokenize'](
                lexical.PYTHON_KERNELS['query_subject'](query))))
            docs = [rng.choice(CORPUS)[:rng.randint(0, 4_000)] for _ in range(rng.randint(0, 30))]
            assert rerank._bm25_scores(terms, docs) == rerank.PYTHON_KERNELS['_bm25_scores'](
                terms, docs)


# ── rerank helpers: text representation and diversity ──────────────────────

_RERANK_URLS = [
    '', 'not a url', 'https://example.com/a', 'https://www.example.com/b',
    'https://a.b.example.co.uk:8443/x', 'https://example.co.uk/x', 'https://x.com.cn/x',
    'https://BÜCHER.de/x', 'https://中国.cn/x', 'http://[::1]:8080/x', 'http://[::1/x',
    'https://user:pw@Example.COM:bad/x', 'https://example.com:99999/x', 'https://a..b.com/x',
    '//example.com/x', 'https://example.com./x', 'https://h.com:/x', 'https://h.com:00080/x',
    'https://1.2.3.4/x', 'https://aws.amazon.com/cloudfront/pricing/',
    'https://blog.cloudflare.com/vs-1', 'https://www.cloudflare.com/compare',
    'https://www.fastly.com/pricing', 'https://cloudflarecost.com/free',
    'https://kubernetes.io/docs/psa', 'https://github.com/rust-lang/rust',
    'https://docs.rs/serde', 'https://bücher.de/x', 'https://例え.テスト/x',
    'https://İ.com/x', 'https://\u212a.com/x', 'https://x.zz.us', 'https://x.gov.uk',
]
_RERANK_QUERIES = [
    '', 'cloudflare fastly', 'cloudflare fastly aws cloudfront', 'kubernetes pod security',
    'python docs', 'site:docs.rs', 'x site:y', 'ſite:x', 'SITE:docs.rs', 'BÜCHER buch',
    'example', 'İSTANBUL ıstanbul', 'compare Cloudflare Fastly free tier pricing limits',
]


def _row(url: str, title: str = '', snippet: str = '', **extra) -> dict:
    return {'url': url, 'title': title, 'snippet': snippet, **extra}


def _sorted_scored(rows: list[dict], scores: list[float]):
    scored = list(zip(scores, range(len(rows)), rows, strict=True))
    scored.sort(key=lambda item: (-item[0], item[1]))
    return scored


def test_rerank_public_names_bind_native_kernels():
    for name in ('_build_doc_text', '_diversify_by_entity', '_domain_key',
                 '_diversify_by_domain', 'build_scoring_texts'):
        assert getattr(rerank, name) is not rerank.PYTHON_KERNELS[name]
        assert getattr(rerank, name).__wrapped__ is rerank.PYTHON_KERNELS[name]
    assert rerank._bm25_scores is native.bm25_scores
    for name in ('build_doc_text', 'build_scoring_texts', 'domain_key',
                 'diversify_by_domain', 'diversify_by_entity'):
        assert hasattr(native, name)


def test_build_doc_text_and_scoring_texts():
    oracle_doc = rerank.PYTHON_KERNELS['_build_doc_text']
    oracle_texts = rerank.PYTHON_KERNELS['build_scoring_texts']
    rng = random.Random(20261130)
    rows = []
    for _ in range(60):
        rows.append({
            'full_content': rng.choice([None, '', ' ', '\n\t',
                                        _random_text(rng, rng.choice([1, 40, 400, 2500]))]),
            'title': rng.choice([None, '', '  ', _random_text(rng, rng.randint(1, 30))]),
            'snippet': rng.choice([None, '', '  ', _random_text(rng, rng.randint(1, 80))]),
        })
    for row in rows:
        query = rng.choice(QUERIES + _RERANK_QUERIES)
        with _python_oracle():
            expected = oracle_doc(row, query)
        assert rerank._build_doc_text(row, query) == expected, (row, query)
        assert native.build_doc_text(row['full_content'], row['title'], row['snippet'],
                                     query) == expected
    for start in range(0, len(rows), 10):
        batch = rows[start:start + 10]
        query = rng.choice(QUERIES + _RERANK_QUERIES)
        with _python_oracle():
            expected = oracle_texts(query, batch)
        assert rerank.build_scoring_texts(query, batch) == expected
        native_rows = [(row['full_content'] if row['full_content'] else None,
                        row['title'], row['snippet']) for row in batch]
        assert native.build_scoring_texts(query, native_rows) == expected


def test_domain_key_and_domain_diversification():
    oracle_key = rerank.PYTHON_KERNELS['_domain_key']
    oracle_domain = rerank.PYTHON_KERNELS['_diversify_by_domain']
    for url in _RERANK_URLS + ['x\ud800y', 'HTTPS://EXAMPLE.COM./x', 'https://x.co.uk']:
        with _python_oracle():
            expected = oracle_key(url)
        assert rerank._domain_key(url) == expected, repr(url)
        if '\ud800' not in url:  # lone surrogates cannot cross into Rust
            assert native.domain_key(url) == expected, repr(url)
    rng = random.Random(20261130)
    for _ in range(120):
        size = rng.randint(0, 9)
        rows = [_row(rng.choice(_RERANK_URLS),
                     _random_text(rng, rng.randint(0, 20)),
                     _random_text(rng, rng.randint(0, 40))) for _ in range(size)]
        scores = [rng.choice([0.0, -1.5, 1.0, 2.0, 2.0, 0.5, 3.25]) for _ in range(size)]
        scored = _sorted_scored(rows, scores)
        query = rng.choice(_RERANK_QUERIES + ['', 'x\u2003site:y'])
        top_k = rng.choice([-2, -1, 0, 1, 2, 3, size, size + 2])
        max_per_domain = rng.choice([0, 1, 2, 3, 5])
        with _python_oracle():
            expected = oracle_domain(query, scored, top_k, max_per_domain)
        actual = rerank._diversify_by_domain(query, scored, top_k, max_per_domain)
        assert [id(row) for row in actual] == [id(row) for row in expected], (
            query, top_k, max_per_domain, [row['url'] for row in scored])
        by_id = {id(item[2]): rank for rank, item in enumerate(scored)}
        assert native.diversify_by_domain(
            query, [item[0] for item in scored], [item[2]['url'] for item in scored],
            top_k, max_per_domain) == [by_id[id(row)] for row in expected]


_ENTITY_URLS = [
    'https://www.cloudflare.com/a', 'https://blog.cloudflare.com/b',
    'https://www.fastly.com/a', 'https://aws.amazon.com/cloudfront/',
    'https://api.github.com/x', 'https://docs.rs/serde', 'https://python.org/x',
    'https://cloudflarecost.com/free', 'https://bücher.de/a', 'https://例え.テスト/a',
    'https://kubernetes.io/docs/psa', 'not a url', '',
]
_ENTITY_QUERIES = [
    '', 'cloudflare fastly', 'cloudflare fastly aws cloudfront', 'aws cloudfront amazon',
    'github python cloudflare', 'cloudflare', 'bücher', 'İstanbul', 'site:docs.rs cloudflare',
    'compare Cloudflare Fastly free tier pricing limits',
]


def test_entity_diversification_matches_python():
    oracle_entity = rerank.PYTHON_KERNELS['_diversify_by_entity']
    rng = random.Random(20261130)
    deferred = 0
    for _ in range(150):
        size = rng.randint(0, 10)
        rows = [_row(rng.choice(_ENTITY_URLS),
                     _random_text(rng, rng.randint(0, 20)),
                     _random_text(rng, rng.randint(0, 40))) for _ in range(size)]
        scores = [rng.choice([0.0, -1.5, 1.0, 2.0, 2.0, 2.0, 0.5, 3.25]) for _ in range(size)]
        scored = _sorted_scored(rows, scores)
        query = rng.choice(_ENTITY_QUERIES)
        top_k = rng.choice([-1, 0, 1, 2, 3, size, size + 2])
        with _python_oracle():
            expected = oracle_entity(query, scored, top_k)
        actual = rerank._diversify_by_entity(query, scored, top_k)
        assert (actual is None) == (expected is None), (query, top_k)
        if expected is not None:
            assert [id(row) for row in actual] == [id(row) for row in expected], (
                query, top_k, [row['url'] for row in scored])
        is_deferred, ranks = native.diversify_by_entity(
            query, [item[0] for item in scored], [item[2]['url'] for item in scored], top_k)
        if is_deferred:
            deferred += 1
            assert ranks is None
            continue
        by_id = {id(item[2]): rank for rank, item in enumerate(scored)}
        expected_ranks = None if expected is None else [by_id[id(row)] for row in expected]
        assert ranks == expected_ranks, (query, top_k, [row['url'] for row in scored])
    # Non-ASCII hosts defer to Python's IDNA 2003 codec.
    assert deferred > 0


def test_rerank_pipeline_matches_python_stack():
    rng = random.Random(20261130)
    for _ in range(40):
        size = rng.randint(0, 7)
        rows = []
        for _ in range(size):
            row = _row(rng.choice(_RERANK_URLS),
                       _random_text(rng, rng.randint(0, 30)),
                       _random_text(rng, rng.randint(0, 60)))
            if rng.random() < 0.5:
                row['full_content'] = _random_text(rng, rng.choice([10, 200, 1500]))
            if rng.random() < 0.6:
                row['rrf_score'] = rng.choice([0.0, 0.25, 1.0, 3.5])
            if rng.random() < 0.6:
                row['engine_count'] = rng.choice([0, 1, 2, 5])
            rows.append(row)
        query = rng.choice(_RERANK_QUERIES + QUERIES)
        top_k = rng.choice([-1, 0, 1, 2, 3, 5, size + 1])
        with _python_oracle():
            expected = rerank.rerank_by_bm25(query, rows, top_k)
        actual = rerank.rerank_by_bm25(query, rows, top_k)
        assert [id(row) for row in actual] == [id(row) for row in expected], (query, top_k)
        semantic = [rng.choice([0.0, -2.0, 0.5, 1.0, 3.0]) for _ in range(size)]
        with _python_oracle():
            expected = rerank.rerank_by_scores(query, rows, top_k, semantic)
        actual = rerank.rerank_by_scores(query, rows, top_k, semantic)
        assert [id(row) for row in actual] == [id(row) for row in expected], (query, top_k)
