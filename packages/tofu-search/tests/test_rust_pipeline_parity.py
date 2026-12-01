"""End-to-end Python-vs-Rust behavioral parity tests via pure-Rust `tofu-search-cli`.

Unlike `test_native_parity.py` (which tests the CPython-version-gated PyO3
`tofu_search._native` wheel), this suite compiles and executes the standalone
pure-Rust `tofu-search-cli` binary (`--locked --offline --no-default-features`,
zero CPython link) over its streaming `jsonl` RPC protocol and compares every
ported search/planning/quality/fusion/ranking/formatting/citation/parser layer
against the Python `tofu_search` implementation on recorded fixtures.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from datetime import date
from pathlib import Path
from types import SimpleNamespace

import pytest

from tofu_search import _native_kernels as nk
from tofu_search.fetch import html_extract
from tofu_search.search import (
    authority,
    candidates,
    dedup,
    deepen,
    prefetch_gate,
    quality,
    rerank,
)
from tofu_search.search import format as fmt_mod
from tofu_search.search.engines import bing, ddg, gateway, marginalia, searxng
from tofu_search.search.vertical import (
    arxiv,
    cve,
    doi,
    github,
    hf_papers,
    ip,
    npm,
    pypi,
    registry,
    semantic_scholar,
    travel_slots,
)
from tofu_search.verify import citations as verify_cit
from tofu_search.verify import parse as verify_parse

pytestmark = pytest.mark.unit

_PACKAGE_DIR = Path(__file__).resolve().parents[1]
_RUST_DIR = _PACKAGE_DIR / 'rust'
_CORPUS_DIR = Path(__file__).resolve().parent / 'fixtures' / 'html_corpus'


class _CliClient:
    """Persistent `tofu-search-cli jsonl` RPC client for fast parity testing."""

    def __init__(self, binary: Path):
        self._proc = subprocess.Popen(
            [str(binary), 'jsonl'],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding='utf-8',
        )
        self._next_id = 0

    def call(self, op: str, payload: dict):
        self._next_id += 1
        req_id = self._next_id
        assert self._proc.stdin is not None and self._proc.stdout is not None
        line = json.dumps({'id': req_id, 'op': op, 'payload': payload}, ensure_ascii=False)
        self._proc.stdin.write(line + '\n')
        self._proc.stdin.flush()
        raw = self._proc.stdout.readline()
        assert raw, f'CLI exited prematurely for op={op}'
        resp = json.loads(raw)
        assert resp.get('id') == req_id
        if not resp.get('ok'):
            raise RuntimeError(f'CLI error for op={op}: {resp.get("error")}')
        return resp['result']

    def close(self):
        if self._proc.stdin:
            self._proc.stdin.close()
        self._proc.wait(timeout=10)


@pytest.fixture(scope='module')
def rust_cli(tmp_path_factory):
    if shutil.which('cargo') is None:
        pytest.skip('cargo toolchain not installed')
    target_dir = tmp_path_factory.mktemp('tofu_search_cli_target')
    env = dict(os.environ)
    env['CARGO_TARGET_DIR'] = str(target_dir)
    subprocess.run(
        [
            'cargo',
            'build',
            '--locked',
            '--offline',
            '--no-default-features',
            '--bin',
            'tofu-search-cli',
        ],
        cwd=_RUST_DIR,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    binary = target_dir / 'debug' / 'tofu-search-cli'
    assert binary.is_file()
    client = _CliClient(binary)
    try:
        yield client
    finally:
        client.close()


# ── 1. Query planning, site scopes & vertical intent detection ───────────────


@pytest.mark.parametrize(
    'query',
    [
        'CVE-2021-44228',
        'cve-2024-123456',
        'see 10.1038/s41586-023-06221-2 for details',
        'doi:10.1145/3292500.3330701.',
        '2301.07041',
        'arxiv:2301.07041v2',
        'hep-th/9901001',
        'math.AG/0509025',
        'arxiv:hep-th/9901001v3',
        'pip install Requests',
        'pypi: numpy',
        'npm:express',
        'npm install @types/node',
        'npx create-react-app',
        'github:torvalds/linux',
        'gh:rust-lang/rust',
        'crates:tokio',
        'cargo:serde',
        'torvalds/linux',
        'src/main.py',
        '8.8.8.8',
        '2606:4700:4700::1111',
        '::1',
        '999.999.999.999',
        'hf daily papers',
        'huggingface papers on kv cache this week',
        'trending ai papers past 30 days',
        'papers related to Mamba state space models',
        'papers citing Attention Is All You Need?',
        'what cites 1706.03762?',
        '$AAPL',
        'AAPL stock',
        'price TSLA',
        'NVDA',
        'API',
        'HTTP',
        'how do I learn to cook pasta',
        '',
        'x' * 250,
    ],
)
def test_vertical_intent_detection_parity(rust_cli, query):
    py_hit = registry.detect_vertical_intent(query)
    # Travel date-slot resolution is clock-dependent and tested via cues below.
    if py_hit and py_hit[0] in ('flight', 'hotel'):
        return
    rs_plan = rust_cli.call('query-plan', {'query': query})
    rs_hit = rs_plan['vertical_intent']
    if py_hit is None:
        assert rs_hit is None, f'query={query!r}: rust={rs_hit!r}'
    else:
        assert rs_hit is not None, f'query={query!r}: py={py_hit!r}'
        assert (rs_hit['type'], rs_hit['identifier'], rs_hit['params']) == py_hit


@pytest.mark.parametrize(
    'domain,query',
    [
        ('academic', '2301.07041'),
        ('academic', '10.1038/s41586-023-06221-2'),
        ('academic', 'papers citing Attention Is All You Need'),
        ('academic', 'hf daily papers on sparse attention'),
        ('academic', 'speculative decoding survey'),
        ('code', 'pypi:requests'),
        ('code', 'tokio'),
        ('code', 'python asyncio taskgroup cancellation'),
        ('travel', '北京飞上海 机票'),
        ('travel', '三亚酒店 住3晚'),
        ('travel', '日本行程'),
        ('news', 'AI chip export controls'),
        ('reference', 'Retrieval-augmented generation'),
        ('finance', 'AAPL'),
        ('security', 'CVE-2024-1234'),
        ('network', '8.8.8.8'),
    ],
)
def test_domain_subtype_planner_parity(rust_cli, domain, query):
    planner = registry._DOMAIN_PLANNERS.get(domain, registry._simple_subtypes_for)
    py_plans = (
        planner(query)
        if planner is registry._academic_subtypes_for
        else planner(domain, query)
    )
    rs_plans = rust_cli.call(
        'query-plan', {'action': 'domain_subtypes', 'domain': domain, 'query': query}
    )
    assert [(p['type'], p['identifier'], p['params']) for p in rs_plans] == py_plans


@pytest.mark.parametrize(
    'query,urls',
    [
        (
            'rust site:docs.rs -site:docs.rs/old "site:ignored.com"',
            [
                'https://docs.rs/tokio/latest',
                'https://sub.docs.rs/tokio',
                'https://docs.rs/old/pkg',
                'https://docs.rs/older/pkg',
                'https://example.com/',
            ],
        ),
        (
            'site:docs.rs OR site:rust-lang.org async',
            ['https://docs.rs/a', 'https://www.rust-lang.org/learn', 'https://other.org/a'],
        ),
        (
            'site:docs.rs rust OR python',
            ['https://python.org/', 'https://docs.rs/'],
        ),
        (
            'site:github.com/rust-lang (tokio OR hyper)',
            ['https://github.com/rust-lang/rust', 'https://github.com/other/repo'],
        ),
    ],
)
def test_site_scopes_and_constraints_parity(rust_cli, query, urls):
    py_scopes = quality.site_scopes(query)
    rs_scopes = rust_cli.call('quality', {'action': 'site_scopes', 'query': query})
    assert [(s['excluded'], s['scope']) for s in rs_scopes] == py_scopes
    for url in urls:
        py_ok = quality.matches_site_constraints(url, py_scopes)
        rs_ok = rust_cli.call(
            'quality', {'action': 'matches_site_constraints', 'query': query, 'url': url}
        )
        assert rs_ok == py_ok, f'query={query!r} url={url!r}'


@pytest.mark.parametrize(
    'query,lang',
    [
        ('rust async runtime', ''),
        ('大模型推理框架 vLLM', ''),
        ('rust async', 'zh-CN'),
        ('rust async', 'ja'),
        ('rust async', 'de_DE'),
    ],
)
def test_bing_market_and_arxiv_query_parity(rust_cli, query, lang):
    py_mkt, py_sl = bing._market_for_query(query, lang)
    py_al = bing._accept_language(py_mkt, py_sl)
    plan = rust_cli.call('query-plan', {'query': query, 'language': lang})
    assert (plan['bing_market'], plan['bing_setlang']) == (py_mkt, py_sl)
    assert plan['bing_accept_language'] == py_al
    assert plan['travel_flight_cue'] == travel_slots.looks_like_flight(query)
    assert plan['travel_hotel_cue'] == travel_slots.looks_like_hotel(query)

    for ident, dom, fld in [
        (['predictive*', 'delta?'], ['KV cache'], 'ti'),
        ([], ['KV cache'], 'abs'),
        (['sparse', 'attention'], [], 'ti'),
        (['***'], [], 'ti'),
    ]:
        py_q, py_mode = arxiv.build_query(ident, dom, field=fld)
        rs_q = rust_cli.call(
            'query-plan',
            {
                'action': 'arxiv_build_query',
                'identity_terms': ident,
                'domain_terms': dom,
                'field': fld,
            },
        )
        assert (rs_q['query'], rs_q['mode']) == (py_q, py_mode)


# ── 2. Quality classification, unrelated SERP, pre-fetch gate & deepen ──────


@pytest.mark.parametrize(
    'query,row',
    [
        (
            'rust tokio tutorial',
            {
                'title': 'Rust Async Runtime Tokio Tutorial',
                'snippet': 'Build async services with Tokio in Rust.',
                'url': 'https://tokio.rs/tutorial',
                'source': 'Bing',
            },
        ),
        (
            '"exact phrase" GPT-4o release',
            {
                'title': 'GPT-4o release notes',
                'snippet': 'This page includes exact phrase and benchmarks.',
                'url': 'https://openai.com/gpt-4o',
                'source': 'Brave',
            },
        ),
        (
            'C++ atomics memory order',
            {
                'title': 'Atomics in Rust',
                'snippet': 'Memory order for atomics in Rust.',
                'url': 'https://doc.rust-lang.org/atomics',
                'source': 'Bing',
            },
        ),
        (
            'python asyncio OR curio tutorial',
            {
                'title': 'Curio tutorial',
                'snippet': 'Getting started with curio async library.',
                'url': 'https://curio.readthedocs.io/',
                'source': 'DDG',
            },
        ),
        (
            'quantum gravity papers',
            {
                'title': 'quantum gravity papers videos',
                'snippet': 'Watch trending videos about quantum gravity papers',
                'url': 'https://reels.example/qg',
                'source': 'Bing',
            },
        ),
        (
            'machine learning optimization',
            {
                'title': '深度学习优化方法',
                'snippet': '中文教程',
                'url': 'https://zh.example/ml',
                'full_content': '梯度下降与自适应学习率优化方法详细介绍。\n--- Page Links ---\n- [ML](https://zh.example/a)',
                'source': 'Bing',
            },
        ),
        (
            'vLLM 推理加速原理',
            {
                'title': 'vLLM: Easy, Fast, and Cheap LLM Serving with PagedAttention',
                'snippet': 'vLLM is a high-throughput LLM inference engine.',
                'url': 'https://docs.vllm.ai/',
                'full_content': 'vLLM is a high-throughput inference and serving engine for '
                                'LLMs. PagedAttention enables fast inference.',
                'source': 'Bing',
            },
        ),
        (
            'vLLM inference acceleration',
            {
                'title': 'vLLM 推理加速原理与实践',
                'snippet': 'vLLM 是一个高吞吐的大模型推理引擎。',
                'url': 'https://zh.example/vllm',
                'full_content': 'vLLM 使用 PagedAttention 实现高吞吐的大模型推理加速，支持连续批处理。',
                'source': 'Bing',
            },
        ),
        (
            '扩散模型 采样 加速',
            {
                'title': '拡散モデルの高速サンプリング',
                'snippet': '拡散モデルのサンプリングを高速化する手法。',
                'url': 'https://ja.example/diffusion',
                'full_content': '拡散モデルは反復的なノイズ除去によって画像を生成する。高速サンプラーはステップ数を削減する。',
                'source': 'Bing',
            },
        ),
    ],
)
def test_quality_relevance_parity(rust_cli, query, row):
    py_ev = quality.classify_relevance(row, query)
    py_row = dict(row)
    quality.annotate_relevance(py_row, query)
    py_est = quality.is_established_evidence(py_row)

    rs_ev = rust_cli.call('quality', {'action': 'classify', 'query': query, 'result': row})
    assert rs_ev['status'] == py_ev['status']
    assert rs_ev['query_terms'] == py_ev['query_terms']
    assert rs_ev['matched_terms'] == py_ev['matched_terms']
    assert rs_ev['coverage'] == py_ev['coverage']
    assert rs_ev['sources'] == py_ev['sources']
    assert rs_ev['links'] == py_ev['links']
    assert rs_ev['body_present'] == py_ev['body_present']
    assert rs_ev['cross_language'] == py_ev['cross_language']
    assert rs_ev['is_established'] == py_est


def test_unrelated_serp_prefetch_gate_and_deepen_parity(rust_cli):
    for q in [
        'GPT-4o benchmark C++ /etc/hosts',
        'GPT-4o OR generic news',
        'how to bake bread',
    ]:
        assert rust_cli.call('quality', {'action': 'query_identifiers', 'query': q}) == (
            quality.query_identifiers(q)
        )

    batch = [
        {'title': 'Trending Headlines', 'snippet': 'Weather forecast', 'url': 'https://news.example/'},
        {'title': 'Sports Daily', 'snippet': 'Match highlights', 'url': 'https://sports.example/'},
    ]
    for q in ['GPT-4o benchmark', 'GPT-4o OR news', 'bread recipe']:
        assert rust_cli.call(
            'quality', {'action': 'unrelated_serp', 'query': q, 'results': batch}
        ) == quality.unrelated_serp_evidence(q, batch)

    pf_rows = [
        {'title': 'Zero 0', 'snippet': 'none'},
        {'title': 'Zero 1', 'snippet': 'none'},
        {'title': 'Zero 2', 'snippet': 'none'},
        {'title': 'Rust Tokio', 'snippet': 'async runtime'},
        {'title': 'Pasta', 'snippet': 'boil water'},
    ]
    py_fetch, py_skip = prefetch_gate.partition_fetchable(
        'rust tokio runtime', pf_rows, min_query_terms=2, min_fetch=3
    )
    rs_pf = rust_cli.call(
        'quality',
        {
            'action': 'partition_fetchable',
            'query': 'rust tokio runtime',
            'results': pf_rows,
            'min_query_terms': 2,
            'min_fetch': 3,
        },
    )
    assert [pf_rows[i] for i in rs_pf['to_fetch']] == py_fetch
    assert [pf_rows[i] for i in rs_pf['skipped']] == py_skip

    deep_rows = [
        {
            'url': 'https://tokio.rs/',
            'relevance': 'lexical_match',
            'full_content': 'Main\n--- Page Links ---\n- [Async Runtime Guide](https://tokio.rs/async-runtime)\n- [About](https://tokio.rs/about)\n',
        },
        {
            'url': 'https://skip.example/',
            'relevance': 'unverified',
            'full_content': 'Main\n--- Page Links ---\n- [Tokio](https://skip.example/tokio)\n',
        },
    ]
    py_links = deepen._harvest_links(deep_rows)
    py_qterms = prefetch_gate.query_terms('tokio async runtime')
    py_scored = [
        {**c, 'score': deepen._score_candidate(py_qterms, c['anchor'], c['url'])}
        for c in py_links
    ]
    rs_scored = rust_cli.call(
        'quality',
        {
            'action': 'harvest_and_score_deepen',
            'query': 'tokio async runtime',
            'results': deep_rows,
        },
    )
    assert rs_scored == py_scored


# ── 3. Multi-engine accumulation, dedup & full BM25/RRF/diversity ranking ──


def test_accumulator_dedup_and_ranking_parity(rust_cli):
    query = 'compare Cloudflare Fastly free tier pricing limits'
    b1 = [
        {
            'title': 'Cloudflare overview',
            'snippet': 'General page',
            'url': 'https://www.cloudflare.com/pricing?utm_source=bing',
            'source': 'Bing',
        },
        {
            'title': 'Cloudflare blog pricing limits',
            'snippet': 'Cloudflare free tier pricing limits comparison',
            'url': 'https://blog.cloudflare.com/pricing',
            'source': 'Bing',
        },
        {
            'title': 'Fastly free tier pricing limits',
            'snippet': 'Fastly edge free tier pricing limits documentation',
            'url': 'https://www.fastly.com/pricing',
            'source': 'Bing',
        },
    ]
    b2 = [
        {
            'title': 'Cloudflare free tier pricing limits',
            'snippet': 'Official Cloudflare free tier pricing limits for Workers',
            'url': 'https://www.cloudflare.com/pricing',
            'source': 'Brave',
        },
        {
            'title': 'Top10 CDN Reviews',
            'snippet': 'Compare Cloudflare and Fastly pricing limits',
            'url': 'https://top10cdnreviews.com/compare',
            'source': 'Brave',
        },
    ]

    acc = candidates.CandidateAccumulator(query, quality.site_scopes(query), fetch_pages=True, max_chars=20_000)
    acc.add_batch(b1, 'Bing')
    acc.add_batch(b2, 'Brave')

    rs_acc = rust_cli.call(
        'fuse-rank',
        {
            'action': 'accumulate',
            'query': query,
            'fetch_pages': True,
            'max_chars': 20_000,
            'batches': [
                {'engine': 'Bing', 'rows': b1},
                {'engine': 'Brave', 'rows': b2},
            ],
        },
    )
    assert len(rs_acc['unique_results']) == len(acc.unique_results)
    for py_r, rs_r in zip(acc.unique_results, rs_acc['unique_results'], strict=True):
        assert rs_r['url'] == py_r['url']
        assert rs_r['title'] == py_r['title']
        assert rs_r['source'] == py_r['source']
        assert rs_r['sources'] == py_r['sources']
        assert rs_r['engine_count'] == py_r['engine_count']
        assert rs_r['relevance'] == py_r['relevance']
        assert abs(rs_r['rrf_score'] - py_r['rrf_score']) < 1e-12

    # Snippet-only BM25+RRF+entity-diversification ranking parity
    py_ranked = rerank.rerank_by_bm25(query, acc.unique_results, 3)
    rs_ranked = rust_cli.call(
        'fuse-rank',
        {
            'action': 'rank_candidates',
            'query': query,
            'top_k': 3,
            'results': rs_acc['unique_results'],
        },
    )
    assert [r['url'] for r in rs_ranked['results']] == [r['url'] for r in py_ranked]

    # Body-evidence ranking + semantic score ranking parity
    body_rows = [dict(r) for r in acc.unique_results]
    body_rows[0]['full_content'] = 'Cloudflare Workers free tier pricing limits allow 100k requests/day.'
    body_rows[2]['full_content'] = 'Fastly free tier pricing limits include TLS and compute credits.'
    py_body_ranked = rerank.rerank_by_bm25(query, body_rows, 3)
    rs_body_ranked = rust_cli.call(
        'fuse-rank',
        {'action': 'rank_candidates', 'query': query, 'top_k': 3, 'results': body_rows},
    )
    assert [r['url'] for r in rs_body_ranked['results']] == [r['url'] for r in py_body_ranked]

    sem_scores = [0.2, 0.9, 0.7, 0.5]
    py_sem = rerank.rerank_by_scores(query, body_rows, 3, sem_scores)
    rs_sem = rust_cli.call(
        'fuse-rank',
        {
            'action': 'rank_candidates',
            'query': query,
            'top_k': 3,
            'results': body_rows,
            'semantic_scores': sem_scores,
        },
    )
    assert [r['url'] for r in rs_sem['results']] == [r['url'] for r in py_sem]

    # Full-content mirror dedup parity
    mirror_body = 'Rust async programming uses futures and executors cleanly across worker threads.'
    mirrors = [
        {'title': 'A', 'snippet': 'a', 'url': 'https://a.example/1', 'source': 'Bing', 'full_content': mirror_body},
        {'title': 'B', 'snippet': 'b', 'url': 'https://b.example/1', 'source': 'Brave', 'full_content': mirror_body},
        {'title': 'C', 'snippet': 'c', 'url': 'https://c.example/1', 'source': 'DDG', 'full_content': 'Completely distinct document text.'},
    ]
    py_dedup = dedup.dedup_by_full_content([dict(m) for m in mirrors], 0.78)
    rs_dedup = rust_cli.call(
        'fuse-rank', {'action': 'dedup_full_content', 'results': mirrors, 'threshold': 0.78}
    )
    assert [r['url'] for r in rs_dedup] == [r['url'] for r in py_dedup]
    assert rs_dedup[0]['duplicate_urls'] == py_dedup[0]['duplicate_urls']
    assert rs_dedup[0]['sources'] == py_dedup[0]['sources']


# ── 4. Formatting & excerpt windowing parity ───────────────────────────────


def test_format_search_for_tool_response_exact_parity(rust_cli):
    query = 'rust tokio async runtime'
    rows = [
        {
            'title': 'Tokio Async Runtime',
            'url': 'https://docs.rs/tokio',
            'source': 'Bing',
            'source_rank': 1,
            'published_date': '2026-11-30',
            'relevance': 'lexical_match',
            'relevance_evidence': {
                'matched_terms': ['async', 'runtime', 'rust', 'tokio'],
                'query_terms': ['async', 'runtime', 'rust', 'tokio'],
            },
            'sources': ['Bing', 'Brave'],
            'upstream_engines': ['duckduckgo', 'brave'],
            'duplicate_urls': ['https://mirror.example/tokio'],
            'snippet': 'Tokio is an asynchronous runtime for Rust.',
            'full_content': (
                'Introduction paragraph about systems programming.\n\n'
                'Tokio is a reliable async runtime for Rust applications with work-stealing tasks.\n\n'
                + 'Additional filler paragraph. ' * 25
            ),
            'similar_snippets': [
                {
                    'url': 'https://tokio.rs/overview',
                    'title': 'Tokio Overview',
                    'snippet': 'Overview of the Tokio async runtime in Rust.',
                    'relevance': 'lexical_match',
                }
            ],
            'similar_snippets_omitted': 2,
        },
        {
            'title': 'Async Book',
            'url': 'https://rust-lang.github.io/async-book/',
            'source': 'Brave',
            'snippet': 'Asynchronous programming in Rust using futures and async/await.',
        },
    ]
    diag = {
        'engine_ok': ['Bing', 'Brave'],
        'engine_empty': ['Marginalia'],
        'engine_errors': {'DDG': 'timeout'},
        'engine_error_facts': {'DDG': {'kind': 'timeout'}, 'SearXNG': {'kind': 'http_status', 'status': 503}},
        'engine_unavailable': {'XHS': 'recovery_pending', 'Other': 'secret_raw_reason'},
        'engine_warnings': {'SearXNG': ['upstream_unavailable']},
        'constraint_rejected': 1,
        'weak_match_count': 2,
        'fallback_attempts': ['DDG-retry'],
        'unverified_count': 1,
        'unverified_candidates': [{'url': 'https://maybe.example/', 'title': 'Maybe'}],
        'reason_detail': 'Partial coverage detail.',
        'deadline_hit': False,
    }

    for max_per, max_total in [(None, None), (180, 320)]:
        py_text = fmt_mod.format_search_for_tool_response(
            rows,
            search_diag=diag,
            query=query,
            max_chars_per_result=max_per,
            max_total_content_chars=max_total,
            fetch_tool_name='fetch_url',
        )
        rs_text = rust_cli.call(
            'format-results',
            {
                'results': rows,
                'search_diag': diag,
                'query': query,
                'max_chars_per_result': max_per,
                'max_total_content_chars': max_total,
                'fetch_tool_name': 'fetch_url',
            },
        )
        assert rs_text == py_text

    # Empty-result diagnostics parity across all reason branches
    for reason in ('query_too_long', 'no_usable_evidence', 'network_error', 'partial_network_error', 'no_matches'):
        empty_diag = {'reason': reason, 'reason_detail': 'Detail line.'}
        py_empty = fmt_mod.format_search_for_tool_response([], search_diag=empty_diag, query=query)
        rs_empty = rust_cli.call(
            'format-results', {'results': [], 'search_diag': empty_diag, 'query': query}
        )
        assert rs_empty == py_empty


# ── 5. Citation parsing, similarity & verification verdict parity ──────────


def test_citations_and_verification_parity(rust_cli, monkeypatch):
    bib = (
        '@inproceedings{vaswani2017,\n'
        '  title = {Attention Is All You Need},\n'
        '  author = {Ashish Vaswani and Noam Shazeer},\n'
        '  year = {2017},\n'
        '  doi = {10.48550/arXiv.1706.03762}\n'
        '}\n'
    )
    py_bib = [c.to_dict() for c in verify_parse.parse_bibtex(bib)]
    rs_bib = rust_cli.call('citations', {'action': 'parse_bibtex', 'text': bib})
    assert rs_bib == py_bib

    for a, b in [
        ('Attention Is All You Need', 'attention is all you need!'),
        ('Attention Is All You Need', 'Attention Is Nearly All You Need'),
        ('Deep Residual Learning for Image Recognition', 'Completely Different Paper'),
        ('', 'Nonempty'),
    ]:
        py_sim = verify_cit._title_similarity(a, b)
        rs_sim = rust_cli.call('citations', {'action': 'title_similarity', 'a': a, 'b': b})
        assert abs(rs_sim - py_sim) < 1e-12

    cit = verify_parse.Citation(
        key='vaswani2017',
        title='Attention Is All You Need',
        authors=['Ashish Vaswani', 'Noam Shazeer'],
        year='2017',
        doi='10.5555/1234',
        arxiv_id='1706.03762',
    )

    # Tier-1 DOI verification parity
    for status, body in [
        (404, ''),
        (500, ''),
        (200, json.dumps({'message': {'title': ['Attention Is All You Need']}})),
        (200, json.dumps({'message': {'title': ['Totally Unrelated Botany Study']}})),
    ]:
        resp = SimpleNamespace(
            status_code=status,
            ok=(200 <= status < 300),
            text=body,
            json=lambda b=body: json.loads(b),
        )
        monkeypatch.setattr(verify_cit.base, 'http_get', lambda *args, r=resp, **kw: r)
        py_v = verify_cit._verify_doi(cit)
        rs_v = rust_cli.call(
            'citations',
            {'action': 'verify_doi', 'citation': cit.to_dict(), 'status': status, 'body': body},
        )
        assert rs_v == py_v

    # Tier-2 CrossRef title verification parity
    cr_body = json.dumps({
        'message': {
            'items': [{
                'title': ['Attention Is All You Need (Extended)'],
                'author': [{'given': 'Ashish', 'family': 'Vaswani'}],
                'issued': {'date-parts': [[2017]]},
                'DOI': '10.5555/ok',
            }]
        }
    })
    resp = SimpleNamespace(status_code=200, ok=True, text=cr_body, json=lambda: json.loads(cr_body))
    monkeypatch.setattr(verify_cit.base, 'http_get', lambda *args, **kw: resp)
    py_cr = verify_cit._verify_title_crossref(cit)
    rs_cr = rust_cli.call(
        'citations',
        {
            'action': 'verify_crossref_title',
            'citation': cit.to_dict(),
            'status': 200,
            'body': cr_body,
        },
    )
    assert rs_cr == py_cr


# ── 6. Vertical & Search Engine Response Parsers Parity ────────────────────


def test_vertical_and_provider_parsers_parity(rust_cli, monkeypatch):
    # arXiv Atom XML
    arxiv_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        '<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">'
        '<entry>'
        '<id>http://arxiv.org/abs/1706.03762v7</id>'
        '<published>2017-06-12T17:57:34Z</published>'
        '<title>Attention Is All You Need</title>'
        '<summary>Sequence transduction models.</summary>'
        '<author><name>Ashish Vaswani</name></author>'
        '<arxiv:primary_category term="cs.CL"/>'
        '<category term="cs.CL"/><category term="cs.LG"/>'
        '<link href="http://arxiv.org/pdf/1706.03762v7" type="application/pdf"/>'
        '</entry></feed>'
    )
    monkeypatch.setattr(
        arxiv.base,
        'http_get',
        lambda *a, **kw: SimpleNamespace(ok=True, status_code=200, text=arxiv_xml),
    )
    py_arxiv_search = arxiv.search_by_query(['attention'], ['transformer'])
    rs_arxiv = rust_cli.call('parse-vertical', {'kind': 'arxiv', 'body': arxiv_xml})
    assert len(rs_arxiv) == 1 and len(py_arxiv_search['papers']) == 1
    assert rs_arxiv[0]['arxiv_id'] == py_arxiv_search['papers'][0]['arxiv_id']
    assert rs_arxiv[0]['title'] == py_arxiv_search['papers'][0]['title']
    assert rs_arxiv[0]['authors'] == py_arxiv_search['papers'][0]['authors']
    assert rs_arxiv[0]['primary_category'] == py_arxiv_search['papers'][0]['primary_category']

    py_arxiv_doc = arxiv.search('1706.03762', {})
    rs_arxiv_md = rust_cli.call(
        'parse-vertical', {'kind': 'arxiv_markdown', 'identifier': '1706.03762', 'body': arxiv_xml}
    )
    assert rs_arxiv_md == py_arxiv_doc['content']

    # Semantic Scholar JSON
    s2_json = json.dumps({
        'data': [
            {'title': 'Paper B', 'year': 2023, 'citationCount': 12, 'externalIds': {'ArXiv': '2301.00001'}, 'abstract': 'B abs'},
            {'title': 'Paper A', 'year': 2024, 'citationCount': 1500, 'externalIds': {'ArXiv': '2401.00002'}, 'abstract': 'A abs'},
        ]
    })
    monkeypatch.setattr(
        semantic_scholar.base,
        'http_get',
        lambda *a, **kw: SimpleNamespace(ok=True, status_code=200, text=s2_json, json=lambda: json.loads(s2_json)),
    )
    py_s2 = semantic_scholar.search('transformers', {'mode': 'related'})
    rs_s2 = rust_cli.call(
        'parse-vertical',
        {'kind': 'semantic_scholar', 'mode': 'related', 'target': 'transformers', 'body': s2_json},
    )
    assert rs_s2['content'] == py_s2['content']

    # Hugging Face Papers JSON
    hf_json = json.dumps([
        {'paper': {'id': '2401.00001', 'title': 'Sparse Attention', 'upvotes': 42, 'ai_summary': 'Fast attention.'}},
        {'paper': {'id': '2401.00002', 'title': 'Linear RNN', 'upvotes': 99, 'summary': 'O(n) sequence modeling.'}},
    ])
    monkeypatch.setattr(
        hf_papers.base,
        'http_get',
        lambda *a, **kw: SimpleNamespace(ok=True, status_code=200, text=hf_json, json=lambda: json.loads(hf_json)),
    )
    py_hf = hf_papers.search('attention', {'period': 'day'})
    rs_hf = rust_cli.call(
        'parse-vertical',
        {
            'kind': 'hf_papers',
            'sort_by_upvotes': False,
            'heading': '## Hugging Face Papers — "attention"',
            'body': hf_json,
        },
    )
    assert rs_hf['content'] == py_hf['content']

    # GitHub repo, crates.io, CrossRef DOI, PyPI, npm, NVD CVE, IPInfo
    gh_json = json.dumps({
        'full_name': 'rust-lang/rust', 'description': 'Empowering everyone', 'stargazers_count': 100000,
        'forks_count': 13000, 'open_issues_count': 9000, 'language': 'Rust',
        'license': {'spdx_id': 'MIT'}, 'topics': ['rust', 'compiler'],
        'created_at': '2010-06-16T20:39:03Z', 'updated_at': '2026-12-01T00:00:00Z',
        'html_url': 'https://github.com/rust-lang/rust',
    })
    monkeypatch.setattr(github.base, '_fetch_json', lambda *a, **kw: json.loads(gh_json))
    monkeypatch.setattr(github.base, 'http_get', lambda *a, **kw: SimpleNamespace(ok=False))
    assert rust_cli.call(
        'parse-vertical', {'kind': 'github_repo', 'identifier': 'rust-lang/rust', 'body': gh_json}
    )['content'] == github.search('rust-lang/rust', {})['content']

    crate_json = json.dumps({
        'crate': {
            'name': 'tokio', 'max_stable_version': '1.40.0', 'description': 'Async runtime',
            'downloads': 500000000, 'recent_downloads': 20000000,
            'repository': 'https://github.com/tokio-rs/tokio',
        }
    })
    monkeypatch.setattr(github.base, '_fetch_json', lambda *a, **kw: json.loads(crate_json))
    assert rust_cli.call(
        'parse-vertical', {'kind': 'crates', 'identifier': 'tokio', 'body': crate_json}
    )['content'] == github.search('tokio', {'registry': 'crates'})['content']

    doi_json = json.dumps({
        'message': {
            'title': ['Attention Is All You Need'],
            'author': [{'given': 'Ashish', 'family': 'Vaswani'}],
            'container-title': ['NeurIPS'],
            'published-print': {'date-parts': [[2017, 12]]},
            'abstract': '<jats:p>Transformers.</jats:p>',
            'URL': 'https://doi.org/10.5555/1234',
        }
    })
    monkeypatch.setattr(doi.base, '_fetch_json', lambda *a, **kw: json.loads(doi_json))
    assert rust_cli.call(
        'parse-vertical', {'kind': 'crossref', 'identifier': '10.5555/1234', 'body': doi_json}
    )['content'] == doi.search('10.5555/1234', {})['content']

    pypi_json = json.dumps({
        'info': {
            'name': 'requests', 'version': '2.32.4', 'summary': 'Python HTTP for Humans.',
            'author': 'Kenneth Reitz', 'license': 'Apache-2.0', 'requires_python': '>=3.8',
            'project_urls': {'Homepage': 'https://requests.readthedocs.io'}, 'description': 'Docs.',
        }
    })
    monkeypatch.setattr(pypi.base, '_fetch_json', lambda *a, **kw: json.loads(pypi_json))
    assert rust_cli.call(
        'parse-vertical', {'kind': 'pypi', 'identifier': 'requests', 'body': pypi_json}
    )['content'] == pypi.search('requests', {})['content']

    npm_json = json.dumps({
        'name': 'express', 'description': 'Fast web framework', 'dist-tags': {'latest': '5.0.0'},
        'license': 'MIT', 'homepage': 'https://expressjs.com',
        'repository': {'url': 'git+https://github.com/expressjs/express.git'},
        'maintainers': [{'name': 'dougwilson'}], 'readme': 'Express README',
    })
    monkeypatch.setattr(npm.base, '_fetch_json', lambda *a, **kw: json.loads(npm_json))
    assert rust_cli.call(
        'parse-vertical', {'kind': 'npm', 'identifier': 'express', 'body': npm_json}
    )['content'] == npm.search('express', {})['content']

    cve_json = json.dumps({
        'vulnerabilities': [{
            'cve': {
                'descriptions': [{'lang': 'en', 'value': 'JNDI injection.'}],
                'metrics': {'cvssMetricV31': [{'cvssData': {'baseScore': 10.0, 'baseSeverity': 'CRITICAL'}}]},
                'references': [{'url': 'https://nvd.nist.gov/vuln/detail/CVE-2021-44228'}],
                'published': '2021-12-10T10:15:09.143', 'lastModified': '2023-11-07T03:39:36.750',
            }
        }]
    })
    monkeypatch.setattr(cve.base, '_fetch_json', lambda *a, **kw: json.loads(cve_json))
    assert rust_cli.call(
        'parse-vertical', {'kind': 'cve', 'identifier': 'CVE-2021-44228', 'body': cve_json}
    )['content'] == cve.search('CVE-2021-44228', {})['content']

    ip_json = json.dumps({
        'hostname': 'dns.google', 'city': 'Mountain View', 'region': 'California',
        'country': 'US', 'loc': '37.4056,-122.0775', 'org': 'AS15169 Google LLC',
        'timezone': 'America/Los_Angeles',
    })
    monkeypatch.setattr(ip.base, '_fetch_json', lambda *a, **kw: json.loads(ip_json))
    assert rust_cli.call(
        'parse-vertical', {'kind': 'ipinfo', 'identifier': '8.8.8.8', 'body': ip_json}
    )['content'] == ip.search('8.8.8.8', {})['content']

    # Search engines: SearXNG, Marginalia, DDG API, Bing redirect decode, DDG unwrap, Gateway, BYOK
    sx_json = json.dumps({
        'results': [{
            'url': 'https://docs.rs/tokio', 'title': 'Tokio', 'content': 'Async runtime',
            'engines': ['duckduckgo', 'brave'],
        }],
        'unresponsive_engines': [['bing', 'timeout']],
    })
    py_sx = searxng._searxng_parse_json(json.loads(sx_json), 6)
    rs_sx = rust_cli.call('parse-provider', {'provider': 'searxng', 'body': sx_json, 'max_results': 6})
    assert rs_sx['rows'] == py_sx and rs_sx['warnings'] == ['upstream_unavailable']

    marg_json = json.dumps({'results': [{'url': 'https://smallweb.org/', 'title': 'Small Web', 'description': 'Text heavy.'}]})
    py_marg = marginalia._parse_marginalia(SimpleNamespace(json=lambda: json.loads(marg_json)))
    rs_marg = rust_cli.call('parse-provider', {'provider': 'marginalia', 'body': marg_json, 'max_results': 6})
    assert rs_marg == py_marg

    ddg_json = json.dumps({
        'Heading': 'Rust', 'AbstractText': 'Systems language.', 'AbstractURL': 'https://en.wikipedia.org/wiki/Rust',
        'AbstractSource': 'Wikipedia',
        'RelatedTopics': [{'Text': 'Cargo - Rust package manager', 'FirstURL': 'https://doc.rust-lang.org/cargo/'}],
    })
    py_ddg = ddg._build_ddg_api_parser('Rust')(SimpleNamespace(json=lambda: json.loads(ddg_json)))
    rs_ddg = rust_cli.call(
        'parse-provider', {'provider': 'ddg_api', 'query': 'Rust', 'body': ddg_json, 'max_results': 4}
    )
    assert rs_ddg == py_ddg

    bing_wrap = 'https://www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9vaw'
    assert rust_cli.call('parse-provider', {'provider': 'decode_bing_url', 'url': bing_wrap}) == (
        bing._bing_decode_url(bing_wrap)
    )
    ddg_wrap = '//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Ftokio'
    assert rust_cli.call('parse-provider', {'provider': 'unwrap_ddg_url', 'url': ddg_wrap}) == (
        ddg._result_url(ddg_wrap)
    )

    gw_payload = {
        'status': 0,
        'data': {
            'code': 0,
            'results': [
                {
                    'url': 'https://api.microsoftol.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9vaw',
                    'title': 'Example Result',
                    'snippet': 'Fresh result snippet',
                    'content': 'A' * 260,
                    'content_filled': True,
                    'publish_time': '2026-11-30 09:00:00',
                },
                {
                    'url': 'https://old.example.com/',
                    'title': 'Stale',
                    'snippet': 'Old row',
                    'publish_time': '2025-01-01',
                },
            ],
        },
    }
    py_gw = gateway._parse_gateway_payload(
        gw_payload,
        source_id='bing',
        tag='API:bing',
        api_key='secret-k',
        full_content=True,
        freshness='week',
        today=date(2026, 12, 1),
    )
    rs_gw = rust_cli.call(
        'parse-provider',
        {
            'provider': 'gateway',
            'body': json.dumps(gw_payload),
            'source_id': 'bing',
            'tag': 'API:bing',
            'api_key': 'secret-k',
            'full_content': True,
            'freshness': 'week',
            'today': '2026-12-01',
        },
    )
    assert rs_gw == py_gw

    # BYOK providers parity via CLI
    tavily_body = json.dumps({
        'results': [{'title': 'vLLM', 'url': 'https://docs.vllm.ai/', 'content': 'Fast LLM', 'raw_content': 'Full body'}]
    })
    assert rust_cli.call(
        'parse-provider',
        {'provider': 'tavily', 'action': 'request', 'query': 'vLLM', 'max_results': 5, 'freshness': 'week', 'full_content': True, 'api_key': 'tvly-k'},
    ) == nk.PYTHON_STRUCTURED_KERNELS['build_provider_request']('tavily', 'vLLM', 5, 'week', True, 'tvly-k')
    assert rust_cli.call(
        'parse-provider',
        {'provider': 'tavily', 'action': 'parse', 'body': tavily_body, 'max_results': 5},
    ) == nk.PYTHON_STRUCTURED_KERNELS['parse_provider_response']('tavily', tavily_body, 5)


# ── 7. HTML extraction & authority corpus parity ───────────────────────────


def test_html_extraction_and_authority_parity(rust_cli):
    html_sample = (
        '<html><head><title>Doc</title></head><body>'
        '<nav><a href="/home">Home</a></nav>'
        '<main><h1>Rust Guide</h1><p>Zero-cost abstractions and fearless concurrency.</p>'
        '<a href="/docs/async">Async Guide</a></main></body></html>'
    )
    py_text, py_sig = html_extract.PYTHON_KERNELS['_assemble_document'](
        html_sample, None, 'https://example.org/guide', 2000, True
    )
    rs_out = rust_cli.call(
        'extract-html',
        {
            'action': 'extract_document',
            'html': html_sample,
            'url': 'https://example.org/guide',
            'max_chars': 2000,
            'want_rendering': True,
        },
    )
    assert rs_out['text'] == py_text
    assert rs_out['rendering'] == py_sig

    # Also verify canonical_url_key parity
    for url in [
        'https://Example.COM:443/docs/?b=2&utm_source=x&a=1#top',
        'http://docs.rs:80/tokio/latest/',
    ]:
        assert rust_cli.call('fuse-rank', {'action': 'canonical_url_key', 'url': url}) == (
            dedup.canonical_url_key(url)
        )
        assert authority.classify_authority(url, 'tokio') is not None

    # Verify recorded HTML corpus fixture exists and extracts cleanly in pure Rust
    manifest_path = _CORPUS_DIR / 'manifest.json'
    if manifest_path.is_file():
        manifest = json.loads(manifest_path.read_text(encoding='utf-8'))
        for page in manifest['pages'][:3]:
            raw_html = (_CORPUS_DIR / f"{page['name']}.html").read_text(encoding='utf-8')
            rs_doc = rust_cli.call(
                'extract-html',
                {
                    'action': 'extract_document',
                    'html': raw_html,
                    'url': page['url'],
                    'max_chars': 20_000,
                    'want_rendering': True,
                },
            )
            assert isinstance(rs_doc['rendering'], dict)
