"""Single-path Rust memory relevance & CLI contract tests.

All pure-Python fallback bodies (`_python_*`) have been retired from
`lib/memory/relevance/{_tokenize,_score,_search}`. These modules route through
the pure-Rust `tofu-memory` engine (compiled PyO3 accelerator when installed,
or the standalone zero-`libpython` `tofu-memory-cli` daemon otherwise).
"""

from __future__ import annotations

import importlib
import json
import random
import subprocess

import pytest

from lib.memory import _rust_bridge as rust_bridge

# The package facade re-exports the function names, so bind the modules
# explicitly rather than through attribute lookup.
score_module = importlib.import_module('lib.memory.relevance._score')
search_module = importlib.import_module('lib.memory.relevance._search')
tokenize_module = importlib.import_module('lib.memory.relevance._tokenize')

pytestmark = [pytest.mark.unit]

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


def test_python_fallback_implementations_are_permanently_removed():
    for mod in (tokenize_module, score_module, search_module):
        fallback_names = [name for name in dir(mod) if name.startswith('_python_')]
        assert fallback_names == [], f'Dual Python fallback survived in {mod.__name__}: {fallback_names}'


def test_cjk_and_latin_tokenization_invariants():
    assert tokenize_module._cjk_tokens('中文海报') == ['中文', '文海', '海报']
    assert tokenize_module._cjk_tokens('好') == ['好']
    assert tokenize_module._cjk_tokens('こんにち') == ['こん', 'んに', 'にち']
    assert tokenize_module._cjk_tokens('hello world 123') == []
    assert tokenize_module._tokenize('flask_migration-test') == ['flask', 'migration', 'test']
    assert tokenize_module._tokenize('the and with THE And') == []


@pytest.mark.parametrize('text', CORPUS_TEXTS + CJK_EXAMPLES)
def test_tokenizer_cli_and_module_parity(text):
    tokens = tokenize_module._tokenize(text)
    cjk = tokenize_module._cjk_tokens(text)
    assert tokens == rust_bridge.call('tokenize', {'action': 'tokenize', 'text': text})
    assert cjk == rust_bridge.call('tokenize', {'action': 'cjk_tokens', 'text': text})


def test_random_text_tokenizer_matches_rust_cli():
    rng = random.Random(41)
    for _ in range(250):
        text = _random_text(rng)
        assert tokenize_module._tokenize(text) == rust_bridge.call(
            'tokenize', {'action': 'tokenize', 'text': text})
        assert tokenize_module._cjk_tokens(text) == rust_bridge.call(
            'tokenize', {'action': 'cjk_tokens', 'text': text})


def test_lone_surrogates_are_handled_cleanly_by_rust():
    text = 'alpha \ud800 beta 中文'
    tokens = tokenize_module._tokenize(text)
    assert 'alpha' in tokens and 'beta' in tokens and '中文' in tokens
    assert tokenize_module._cjk_tokens(text) == ['中文']

    documents = [['alpha'], ['beta']]
    scores = score_module._score_token_documents(text, iter(documents))
    assert [idx for idx, _s in scores] == [0, 1]
    assert all(s > 0.0 for _idx, s in scores)

    items = ['alpha \ud800', 'beta']
    item_scores = score_module.score_items(text, items)
    assert len(item_scores) == 2

    memories = [
        {'id': 'a', 'name': 'alpha \ud800', 'description': 'needle', 'tags': []},
        {'id': 'b', 'name': 'beta', 'description': '', 'tags': []},
    ]
    shortlist = search_module.filter_relevant_memories(memories, text, top_k=1)
    assert len(shortlist) == 1
    assert shortlist[0] is memories[0] or shortlist[0] is memories[1]

    ranked = search_module._score_corpus(text, iter(memories))
    assert len(ranked) == 2

    index = score_module.TokenCorpusIndex(iter([['alpha'], ['beta']]))
    assert index.score(text) == scores


def test_empty_and_stop_word_queries():
    assert score_module._score_token_documents('', [['needle']]) == []
    assert score_module._score_token_documents('the and', [['needle']]) == []
    assert score_module.score_items('', ['needle']) == []
    assert score_module.score_items('needle', []) == []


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
def test_shortlist_preserves_object_identity_and_passthrough(seed):
    rng = random.Random(seed)
    memories = [
        _random_memory(rng, index)
        for index in range(rng.randrange(1, 30))
    ]
    query = _random_words(rng, rng.randrange(1, 6))
    for top_k in (0, 1, 2, 5, 30, 100):
        selected = search_module.filter_relevant_memories(
            memories, query, top_k=top_k)
        if len(memories) <= top_k:
            assert selected is memories
        else:
            assert len(selected) <= top_k
            mem_ids = {id(m) for m in memories}
            assert all(id(m) in mem_ids for m in selected)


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


def test_rust_cli_single_shot_subcommands_and_fail_closed_bridge():
    cli_bin = rust_bridge.resolve_cli_bin()
    ping = subprocess.run(
        [cli_bin, 'ping'], capture_output=True, text=True, check=True, timeout=15)
    assert json.loads(ping.stdout)['status'] == 'ok'

    tok = subprocess.run(
        [cli_bin, 'tokenize', '--json', json.dumps({'action': 'tokenize', 'text': '中文海报 memory_lock'})],
        capture_output=True, text=True, check=True, timeout=15)
    assert json.loads(tok.stdout) == ['memory', 'lock', '中文', '文海', '海报']

    red = subprocess.run(
        [cli_bin, 'redact', '--json', json.dumps({'action': 'redact_secret_shapes', 'text': 'api_key=supersecretvalue123'})],
        capture_output=True, text=True, check=True, timeout=15)
    assert json.loads(red.stdout) == 'api_key=[redacted]'

    try:
        rust_bridge.set_cli_bin('/nonexistent/tofu-memory-cli-missing')
        with pytest.raises(RuntimeError, match='not executable'):
            rust_bridge.call('ping', {})
    finally:
        rust_bridge.set_cli_bin(None)
