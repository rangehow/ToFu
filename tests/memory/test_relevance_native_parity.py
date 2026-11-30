"""Native memory relevance kernels match the Python oracle.

The extension is preferred by `lib/memory/relevance/{_tokenize,_score,_search}`;
the `_python_*` bodies remain the behavioral oracle. This file pins token
lists, BM25 rankings, shortlist selection, empty-input passthrough and the
existing prefetch index contract against seeded CJK/Latin/mixed corpora.
"""

from __future__ import annotations

import importlib
import random

import pytest

# The package facade re-exports the function names, so bind the modules
# explicitly rather than through attribute lookup.
score_module = importlib.import_module('lib.memory.relevance._score')
search_module = importlib.import_module('lib.memory.relevance._search')
tokenize_module = importlib.import_module('lib.memory.relevance._tokenize')

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(
        tokenize_module._native is None,
        reason='native memory extension absent',
    ),
]

CORPUS_TEXTS = [
    '',
    'flask_migration-test',
    '生成海报 generate_image NO-TEXT',
    '中文海报渲染缺陷 缓存 生成',
    'run_command streaming via tool_progress sse',
    'lib/memory/storage/_dirs.py startup',
    'こんにちは カタカナ ひらがな',
    'the and with THE And',
    'École İstanbul ΣΟΦΟΣ Straße',
    '!!! --- ___ ,,,',
    'AI 2026 mixed_中文-and-English',
]
# The exact examples the Python owner's CJK test pins.
CJK_EXAMPLES = ['中文海报', '好', 'こんにち', 'hello world 123']

ALPHABET = (
    list('abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_- .,:;!?/\n\t')
    + list('中文海报渲染缓存生成')
    + list('こんにちはカタカナ')
    + list('éÉßİıΣσςΩ')
    + ['\u212a', 'ﬀ']
)

VOCABULARY = [
    'memory', 'lock', 'convoy', 'startup', 'scan', 'prefetch', 'bm25',
    'storage', 'flask', 'migration', 'snake_case', 'kebab-case', 'the',
    'and', '中文海报', '缓存', 'gil', 'thread', 'x',
    'lib/memory/storage/_dirs.py',
]


def _random_text(rng: random.Random) -> str:
    return ''.join(
        rng.choice(ALPHABET) for _ in range(rng.randrange(0, 48)))


def _random_words(rng: random.Random, count: int) -> str:
    return ' '.join(rng.choice(VOCABULARY) for _ in range(count))


def _random_memory(rng: random.Random, index: int) -> dict:
    memory = {
        'id': f'memory-{index}',
        'name': _random_words(rng, rng.randrange(0, 4)),
        'description': _random_words(rng, rng.randrange(0, 12)),
    }
    if rng.random() < 0.6:
        memory['trigger'] = _random_words(rng, rng.randrange(0, 3))
    if rng.random() < 0.8:
        memory['tags'] = [
            rng.choice(VOCABULARY) for _ in range(rng.randrange(0, 3))]
    if rng.random() < 0.5:
        memory['body'] = _random_words(rng, rng.randrange(0, 20))
    return memory


def _assert_scores_match(native, oracle):
    assert [index for index, _score in native] == [
        index for index, _score in oracle]
    assert [score for _index, score in native] == pytest.approx(
        [score for _index, score in oracle], rel=1e-12, abs=1e-12)


@pytest.mark.parametrize('text', CORPUS_TEXTS + CJK_EXAMPLES)
def test_tokenizer_matches_the_python_oracle(text):
    assert tokenize_module._tokenize(text) == tokenize_module._python_tokenize(text)
    assert tokenize_module._cjk_tokens(text) == tokenize_module._python_cjk_tokens(text)


def test_random_text_tokenizer_matches_the_python_oracle():
    rng = random.Random(41)
    for _ in range(1500):
        text = _random_text(rng)
        assert tokenize_module._tokenize(text) == tokenize_module._python_tokenize(text), text
        assert tokenize_module._cjk_tokens(text) == tokenize_module._python_cjk_tokens(text), text


def test_lone_surrogates_fall_back_to_the_python_oracle():
    text = 'alpha \ud800 beta 中文'
    assert tokenize_module._tokenize(text) == tokenize_module._python_tokenize(text)
    assert tokenize_module._cjk_tokens(text) == tokenize_module._python_cjk_tokens(text)

    documents = [['alpha'], ['beta']]
    native_scores = score_module._score_token_documents(text, iter(documents))
    oracle_scores = score_module._python_score_token_documents(text, iter(documents))
    assert [index for index, _score in native_scores] == [
        index for index, _score in oracle_scores]
    assert [score for _index, score in native_scores] == pytest.approx(
        [score for _index, score in oracle_scores], rel=1e-12, abs=1e-12)

    items = ['alpha \ud800', 'beta']
    _assert_scores_match(
        score_module.score_items(text, items),
        score_module._python_score_items(text, items),
    )

    memories = [
        {'id': 'a', 'name': 'alpha \ud800', 'description': 'needle', 'tags': []},
        {'id': 'b', 'name': 'beta', 'description': '', 'tags': []},
    ]
    assert [id(memory) for memory in search_module.filter_relevant_memories(
        memories, text, top_k=1)] == [id(memory) for memory in
        search_module._python_filter_relevant_memories(memories, text, top_k=1)]
    assert [memory['id'] for _score, memory in search_module._score_corpus(
        text, iter(memories))] == [memory['id'] for _score, memory in
        search_module._python_score_corpus(text, iter(memories))]

    index = score_module.TokenCorpusIndex(iter([['alpha'], ['beta']]))
    assert [index_value for index_value, _score in index.score(text)] == [
        index_value for index_value, _score in
        score_module._python_score_token_documents(
            text, iter([['alpha'], ['beta']]))]


def test_empty_and_stop_word_queries_match():
    assert score_module._score_token_documents('', [['needle']]) == []
    assert score_module._score_token_documents('the and', [['needle']]) == []
    assert score_module.score_items('', ['needle']) == []
    assert score_module.score_items('needle', []) == []
    assert score_module._python_score_items('', ['needle']) == []
    assert score_module._python_score_items('needle', []) == []


@pytest.mark.parametrize('seed', range(8))
def test_streaming_bm25_matches_the_python_oracle(seed):
    rng = random.Random(seed)
    documents = [
        tokenize_module._tokenize(_random_text(rng))
        for _ in range(rng.randrange(1, 40))
    ]
    query = _random_text(rng)
    native = score_module._score_token_documents(query, iter(documents))
    oracle = score_module._python_score_token_documents(
        query, iter(documents))
    _assert_scores_match(native, oracle)


@pytest.mark.parametrize('seed', range(8))
def test_corpus_index_scores_exactly_like_streaming(seed):
    rng = random.Random(seed)
    texts = [_random_text(rng) for _ in range(rng.randrange(1, 50))]
    tokens = [tokenize_module._tokenize(text) for text in texts]
    index = score_module.TokenCorpusIndex(iter(tokens))
    for _ in range(5):
        query = _random_text(rng)
        assert index.score(query) == score_module._score_token_documents(
            query, iter(tokens))


@pytest.mark.parametrize('seed', range(8))
def test_snippet_scoring_matches_the_python_oracle(seed):
    rng = random.Random(seed)
    items = [_random_text(rng) for _ in range(rng.randrange(0, 12))]
    query = _random_text(rng)
    _assert_scores_match(
        score_module.score_items(query, items),
        score_module._python_score_items(query, items),
    )


@pytest.mark.parametrize('seed', range(12))
def test_shortlist_selection_matches_the_python_oracle(seed):
    rng = random.Random(seed)
    memories = [
        _random_memory(rng, index)
        for index in range(rng.randrange(1, 30))
    ]
    query = _random_words(rng, rng.randrange(1, 6))
    for top_k in (0, 1, 2, 5, 30, 100):
        native = search_module.filter_relevant_memories(
            memories, query, top_k=top_k)
        oracle = search_module._python_filter_relevant_memories(
            memories, query, top_k=top_k)
        if len(memories) <= top_k:
            assert native is memories and oracle is memories
        assert [id(memory) for memory in native] == [
            id(memory) for memory in oracle]


def test_filter_passthrough_cases_return_the_same_list():
    memories = [
        {'id': 'a', 'name': 'memory lock', 'description': '', 'tags': []},
        {'id': 'b', 'name': 'convoy', 'description': '', 'tags': []},
    ]
    assert search_module.filter_relevant_memories(memories, '') is memories
    assert search_module.filter_relevant_memories(memories, 'the') is memories
    assert search_module.filter_relevant_memories(
        memories, 'memory', top_k=5) is memories
    assert search_module.filter_relevant_memories([], 'memory') == []


@pytest.mark.parametrize('seed', range(8))
def test_body_corpus_scoring_matches_the_python_oracle(seed):
    rng = random.Random(seed)
    memories = [
        _random_memory(rng, index)
        for index in range(rng.randrange(1, 20))
    ]
    query = _random_words(rng, rng.randrange(1, 5))
    for include_body in (False, True):
        for retain_body in (False, True):
            native = search_module._score_corpus(
                query, iter(memories),
                include_body=include_body, retain_body=retain_body)
            oracle = search_module._python_score_corpus(
                query, iter(memories),
                include_body=include_body, retain_body=retain_body)
            assert [memory['id'] for _score, memory in native] == [
                memory['id'] for _score, memory in oracle]
            assert [score for score, _memory in native] == pytest.approx(
                [score for score, _memory in oracle], rel=1e-12, abs=1e-12)
            assert [memory for _score, memory in native] == [
                memory for _score, memory in oracle]
            if include_body and not retain_body:
                assert all(
                    memory.get('body') == '' or not memory.get('body')
                    for _score, memory in native)


def test_body_retention_does_not_mutate_the_source_memories():
    memories = [{
        'id': 'body',
        'name': 'needle',
        'description': '',
        'tags': [],
        'body': 'needle evidence',
    }]
    ranked = search_module._score_corpus(
        'needle', iter(memories), include_body=True, retain_body=False)
    assert ranked[0][1] is not memories[0]
    assert ranked[0][1]['body'] == ''
    assert memories[0]['body'] == 'needle evidence'


def test_ranked_scores_are_sorted_best_first():
    memories = [
        {'id': 'noise', 'name': 'unrelated', 'description': '', 'tags': []},
        {'id': 'hit', 'name': 'memory lock', 'description': '', 'tags': []},
        {'id': 'tie', 'name': 'memory lock', 'description': '', 'tags': []},
    ]
    ranked = search_module._score_corpus('memory lock', iter(memories))
    assert [memory['id'] for _score, memory in ranked] == ['hit', 'tie', 'noise']
    assert ranked[0][0] == ranked[1][0]
    assert ranked[2][0] == 0.0
