"""Python oracle vs native kernel latency over the memory relevance corpus.

Run from the repository root with the staged wheel first on PYTHONPATH::

    PYTHONPATH=$TMPDIR/stage:$PWD .venv/bin/python3 \
        packages/tofu-memory/bench/bench_relevance.py

Inputs, warmup and iteration counts are fixed here on purpose: the benchmark
exists to accept or reject the port, not to be tuned. Both sides receive the
same corpus objects, and the report prints the native module path so a stale
or shared-checkout import cannot pass as evidence.
"""

from __future__ import annotations

import importlib
import json
import platform
import statistics
import sys
import time

import tofu_memory

TOKENIZE = importlib.import_module('lib.memory.relevance._tokenize')
SCORE = importlib.import_module('lib.memory.relevance._score')
SEARCH = importlib.import_module('lib.memory.relevance._search')

TOP_K = 30
MEMORY_COUNT = 2_000
ITEM_COUNT = 1_000
WARMUP = 3
ITERATIONS = 20

LATIN = [
    'memory', 'lock', 'convoy', 'startup', 'scan', 'prefetch', 'bm25',
    'storage', 'flask', 'migration', 'snake_case', 'kebab-case', 'streaming',
    'tool_progress', 'sse', 'parser', 'rollback', 'render', 'cache',
    'breakpoint', 'anthropic', 'prompt', 'ttl', 'proxy', 'install',
]
CJK = ['中文海报', '缓存', '渲染', '生成', '启动扫描', '流式输出', '内核移植']
TAGS = ['memory', 'search', 'bm25', '中文', 'storage', 'perf']


def _corpus():
    import random

    rng = random.Random(20261130)
    memories = []
    for index in range(MEMORY_COUNT):
        words = [rng.choice(LATIN) for _ in range(rng.randrange(2, 12))]
        if rng.random() < 0.35:
            words.append(rng.choice(CJK))
        description = ' '.join(words)
        body_words = [rng.choice(LATIN + CJK) for _ in range(rng.randrange(0, 110))]
        memories.append({
            'id': f'memory-{index}',
            'name': ' '.join(rng.choice(LATIN) for _ in range(rng.randrange(1, 4))),
            'description': description,
            'trigger': rng.choice(LATIN) if rng.random() < 0.5 else '',
            'tags': [rng.choice(TAGS) for _ in range(rng.randrange(0, 4))],
            'body': ' '.join(body_words),
        })
    snippets = [
        ' '.join(rng.choice(LATIN + CJK) for _ in range(rng.randrange(1, 14)))
        for _ in range(ITEM_COUNT)
    ]
    return memories, snippets, 'streaming memory lock 中文海报 缓存 storage bm25 render'


def _timed(function, warmup=WARMUP, iterations=ITERATIONS):
    for _ in range(warmup):
        function()
    samples = []
    for _ in range(iterations):
        started = time.perf_counter()
        function()
        samples.append((time.perf_counter() - started) * 1000.0)
    samples.sort()
    p95 = samples[min(len(samples) - 1, int(round(0.95 * (len(samples) - 1))))]
    return {
        'median_ms': statistics.median(samples),
        'p95_ms': p95,
        'min_ms': samples[0],
    }


def _python_index(texts):
    previous = SCORE._native
    SCORE._native = None
    try:
        return SCORE.TokenCorpusIndex(
            TOKENIZE._python_tokenize(text) for text in texts)
    finally:
        SCORE._native = previous


def _report(name, python_samples, native_samples):
    speedup = python_samples['median_ms'] / native_samples['median_ms']
    return {
        'benchmark': name,
        'python_oracle_median_ms': round(python_samples['median_ms'], 3),
        'python_oracle_p95_ms': round(python_samples['p95_ms'], 3),
        'native_median_ms': round(native_samples['median_ms'], 3),
        'native_p95_ms': round(native_samples['p95_ms'], 3),
        'median_speedup': round(speedup, 2),
    }


def main():
    if TOKENIZE._native is None:
        raise SystemExit('tofu_memory is not importable; stage the wheel first')
    memories, snippets, query = _corpus()
    documents = [
        TOKENIZE._memory_document_text(memory, include_body=True)
        for memory in memories
    ]
    token_documents = [TOKENIZE._tokenize(document) for document in documents]
    python_index = _python_index(documents)
    native_index = SCORE.TokenCorpusIndex(
        TOKENIZE._tokenize(document) for document in documents)

    rows = [
        _report(
            'tokenize (2000 memory documents)',
            _timed(lambda: [TOKENIZE._python_tokenize(text) for text in documents]),
            _timed(lambda: [TOKENIZE._tokenize(text) for text in documents]),
        ),
        _report(
            'filter_relevant_memories (2000 -> 30)',
            _timed(lambda: SEARCH._python_filter_relevant_memories(
                memories, query, top_k=TOP_K)),
            _timed(lambda: SEARCH.filter_relevant_memories(
                memories, query, top_k=TOP_K)),
        ),
        _report(
            'score_items (1000 snippets)',
            _timed(lambda: SCORE._python_score_items(query, snippets)),
            _timed(lambda: SCORE.score_items(query, snippets)),
        ),
        _report(
            'score_token_documents (2000 pre-tokenized docs)',
            _timed(lambda: SCORE._python_score_token_documents(
                query, iter(token_documents))),
            _timed(lambda: SCORE._score_token_documents(
                query, iter(token_documents))),
        ),
        _report(
            'TokenCorpusIndex.score (2000 docs, index retained)',
            _timed(lambda: python_index.score(query)),
            _timed(lambda: native_index.score(query)),
        ),
        _report(
            'score_corpus body search (2000 docs)',
            _timed(lambda: SEARCH._python_score_corpus(
                query, iter(memories), include_body=True, retain_body=False),
                warmup=2, iterations=12),
            _timed(lambda: SEARCH._score_corpus(
                query, iter(memories), include_body=True, retain_body=False),
                warmup=2, iterations=12),
        ),
    ]

    report = {
        'native_module': tofu_memory.__file__,
        'lib_module': sys.modules['lib'].__file__,
        'python': platform.python_version(),
        'platform': platform.platform(),
        'machine': platform.machine(),
        'corpus': {
            'memories': MEMORY_COUNT,
            'snippets': ITEM_COUNT,
            'query': query,
            'top_k': TOP_K,
            'warmup': WARMUP,
            'iterations': ITERATIONS,
        },
        'results': rows,
    }
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
