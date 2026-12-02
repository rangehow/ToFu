"""Standalone Rust CLI daemon vs PyO3 accelerator latency over the memory corpus.

Run from the repository root::

    PYTHONPATH=$PWD .venv/bin/python3 packages/tofu-memory/bench/bench_relevance.py
"""

from __future__ import annotations

import importlib
import json
import platform
import statistics
import sys
import time

from lib.memory import _rust_bridge as rust_bridge

TOKENIZE = importlib.import_module('lib.memory.relevance._tokenize')
SCORE = importlib.import_module('lib.memory.relevance._score')
SEARCH = importlib.import_module('lib.memory.relevance._search')

TOP_K = 30
MEMORY_COUNT = 2_000
ITEM_COUNT = 1_000
WARMUP = 2
ITERATIONS = 10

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
        'median_ms': round(statistics.median(samples), 3),
        'p95_ms': round(p95, 3),
        'min_ms': round(samples[0], 3),
    }


def main():
    memories, snippets, query = _corpus()
    documents = [
        TOKENIZE._memory_document_text(memory, include_body=True)
        for memory in memories
    ]
    token_documents = [TOKENIZE._tokenize(document) for document in documents]
    index = SCORE.TokenCorpusIndex(iter(token_documents))

    rows = [
        {'benchmark': 'filter_relevant_memories (2000 -> 30)', **_timed(lambda: SEARCH.filter_relevant_memories(memories, query, top_k=TOP_K))},
        {'benchmark': 'score_items (1000 snippets)', **_timed(lambda: SCORE.score_items(query, snippets))},
        {'benchmark': 'TokenCorpusIndex.score (2000 docs)', **_timed(lambda: index.score(query))},
        {'benchmark': 'score_corpus body search (2000 docs)', **_timed(lambda: SEARCH._score_corpus(query, iter(memories), include_body=True, retain_body=False), warmup=1, iterations=5)},
    ]

    report = {
        'cli_binary': rust_bridge.resolve_cli_bin(),
        'pyo3_loaded': TOKENIZE._native is not None,
        'lib_module': sys.modules['lib'].__file__,
        'python': platform.python_version(),
        'platform': platform.platform(),
        'machine': platform.machine(),
        'results': rows,
    }
    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
