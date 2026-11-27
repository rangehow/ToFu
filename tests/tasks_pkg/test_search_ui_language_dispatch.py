"""Search locale parity through stream prefetch, dispatch and the real Bing adapter.

Only network transport is replaced. Both paths use the normal tool-call parser
and dispatcher; the streaming path first enters the round's real accumulator.
The engine selection and page fetching are constrained by the test harness,
not by the model-facing tool arguments.
"""
import json
import threading
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace

import pytest

from lib.conv_config._resolve import resolve_conv_config
from lib.identity import PrincipalContext
from lib.tasks_pkg.handlers.search import _core, _handlers
from lib.tasks_pkg.orchestrator._round_open import build_stream_accumulator
from lib.tasks_pkg.tool_dispatch._parse import parse_tool_calls
from lib.tasks_pkg.tool_dispatch.api import execute_tool_pipeline
from lib.tools.contracts import adapt_legacy_tool_contract
from lib.tools.search import build_search_tool

pytestmark = pytest.mark.unit
pytest_plugins = ('tests._chat_sidecar',)


@pytest.fixture
def engine(monkeypatch, chat_sidecar):
    from tofu_search import config as search_config
    from tofu_search.search import orchestrator
    from tofu_search.search.engines import bing

    # Isolate the standalone engine defaults from any other test's host setup.
    monkeypatch.setattr(search_config, '_global_config', search_config.SearchConfig())
    real_perform = _core.perform_web_search
    class Calls(list):
        gate = None
        entered = threading.Event()
        contexts = None

    calls = Calls()
    calls.contexts = []
    lock = threading.Lock()

    def transport(**kwargs):
        with lock:
            calls.append(dict(kwargs['params']))
        gate = calls.gate
        if gate is not None:
            calls.entered.set()
            gate.wait(timeout=10)
        query, market = kwargs['query'], kwargs['params']['mkt']
        return [{'title': f'{query} evidence {market}',
                 'snippet': f'{query} evidence {market}',
                 'url': 'https://example.test/evidence', 'source': 'Bing'}]

    def search(query, **kwargs):
        with lock:
            config = kwargs.get('config')
            calls.contexts.append((query, config.search_language if config else None))
        return real_perform(query, engines=['Bing'], fetch_pages=False,
                            filter_pages=False, rerank=False, deepen=False, **kwargs)

    monkeypatch.setattr(bing, 'http_search_get', transport)
    monkeypatch.setattr(orchestrator, 'search_bing', bing.search_bing)
    monkeypatch.setattr(_core, 'perform_web_search', search)
    return calls


def make_task(owner, cfg, *, attempt='default'):
    schema = build_search_tool()
    return {
        'id': f'search-task-{owner}-{attempt}', 'convId': f'conversation-{owner}',
        '_userId': owner,
        '_principalContext': PrincipalContext.user(
            subject_id=f'user:{owner}', owner_user_id=owner).to_payload(),
        'status': 'running', 'aborted': False,
        'model': 'test-model', 'events': [], 'events_lock': threading.Lock(),
        'toolRounds': [], '_attended': False, 'lastUserQuery': 'original question',
        'config': cfg,
        '_tool_env': SimpleNamespace(resolve=lambda name: _handlers._handle_web_search,
            write_names=set(), idempotent_names={'web_search'}, confirmation_names=set()),
        '_toolContractDocumentsByName': {
            'web_search': adapt_legacy_tool_contract(schema).search_document()},
        '_executable_tool_catalog': [schema],
    }


def dispatch(task, args, *, streaming):
    call = {'id': 'search-call', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args, ensure_ascii=False)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = None
    try:
        if streaming:
            accumulator = build_stream_accumulator(task, SimpleNamespace(tool_round_num=0),
                                                   task['config'], 0, False)
            accumulator.on_tool_call_ready(call)
            assert accumulator.submitted_count == 1
            accumulator.reconcile_announced_rounds(assistant)
            assert accumulator.inject_into_cache(task) == 1
        parsed, _ = parse_tool_calls(
            assistant, task, round_num=0,
            tool_round_num=accumulator.tool_round_num if accumulator else 0,
            project_enabled=False,
            early_announced=accumulator.announced_tc_map if accumulator else None)
        messages = [assistant]
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[build_search_tool()], messages=messages,
            all_search_results_text=[], round_num=0, model='test-model')
        return parsed[0][5], messages[-1]['content']
    finally:
        if accumulator is not None:
            accumulator.close(wait=True)


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
@pytest.mark.parametrize('stored,override,active,market,language', [
    ('en', 'zh', True, 'zh-CN', 'zh-hans'),
    ('zh', 'en', True, 'en-US', 'en'),
    ('en', 'zh', False, 'en-US', 'en'),
    ('zh', 'ja', True, 'ja-JP', 'ja'),
    (None, None, True, None, None),
], ids=['active-zh', 'active-en', 'inactive-stored-en', 'explicit-ja', 'unconfigured'])
def test_search_locale_matches_real_dispatch_and_streaming(
        engine, batch, stored, override, active, market, language):
    cfg = resolve_conv_config(conv_settings={'uiLang': stored},
                              overrides={'uiLang': override}, is_active=active)
    cfg['autoApply'] = True
    # The language directive is query text, not a web_search language argument.
    # A configured UI language wins the engine market without rewriting it.
    english = 'lang:ja quasar calibration'
    chinese = '量子 计量 数据'
    args = ({'query': 'ignored top-level query', 'freshness': 'week', 'vertical': 'off',
             'queries': [{'query': english, 'freshness': 'day'}, {'query': chinese}]}
            if batch else {'query': english, 'freshness': 'day', 'vertical': 'off'})
    expected_queries = [english, chinese] if batch else [english]

    observed = []
    for streaming in (False, True):
        before = len(engine)
        before_context = len(engine.contexts)
        task = make_task(100, dict(cfg), attempt='stream' if streaming else 'ordinary')
        row, content = dispatch(task, args, streaming=streaming)
        actual = sorted(engine[before:], key=lambda item: item['q'])
        assert len(actual) == len(expected_queries), (streaming, actual, content)
        expected = []
        for query in sorted(expected_queries):
            fallback = ('zh-CN', 'zh-hans') if query == chinese else ('en-US', 'en')
            mkt, lang = (market, language) if market else fallback
            params = {'q': query, 'mkt': mkt, 'setlang': lang,
                      'filters': 'ex1:"ez1"' if query == english else 'ex1:"ez2"'}
            expected.append(params)
        assert actual == expected
        search_language = cfg.get('uiLang') or None
        assert sorted(engine.contexts[before_context:]) == [
            (query, search_language) for query in sorted(expected_queries)]
        assert row['status'] == 'done'
        if streaming:
            assert row['cacheSource'] == 'prefetch'
        observed.append(actual)
    assert observed[0] == observed[1]


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_concurrent_owners_keep_search_locale_and_prefetch_results_separate(engine, batch):
    args = ({'queries': [{'query': 'quasar calibration'}, {'query': 'quasar detector'}],
             'vertical': 'off'} if batch else
            {'query': 'quasar calibration', 'vertical': 'off'})
    count = 2 if batch else 1
    engine.gate = threading.Barrier(2 * count)
    zh = make_task(201, {'uiLang': 'zh', 'autoApply': True})
    en = make_task(202, {'uiLang': 'en', 'autoApply': True})
    with ThreadPoolExecutor(max_workers=2) as pool:
        futures = [pool.submit(dispatch, task, args, streaming=True) for task in (zh, en)]
        outcomes = [future.result(timeout=30) for future in futures]
    engine.gate = None

    assert len(engine) == 2 * count
    assert sorted(item['mkt'] for item in engine) == ['en-US'] * count + ['zh-CN'] * count
    assert zh['_tool_result_cache'] is not en['_tool_result_cache']
    for (row, _content), expected, foreign in zip(outcomes, ('zh-CN', 'en-US'), ('en-US', 'zh-CN')):
        assert row['status'] == 'done' and row['cacheSource'] == 'prefetch'
        titles = ' '.join(item['title'] for item in row['results'])
        assert expected in titles and foreign not in titles


def test_cancelled_prefetch_does_not_publish_or_block_another_owner(engine):
    args = {'query': 'quasar calibration', 'vertical': 'off'}
    call = {'id': 'cancelled-search', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    cancelled = make_task(301, {'uiLang': 'zh', 'autoApply': True})
    other = make_task(302, {'uiLang': 'en', 'autoApply': True})
    blocked = threading.Event()
    engine.gate = blocked
    accumulator = build_stream_accumulator(
        cancelled, SimpleNamespace(tool_round_num=0), cancelled['config'], 0, False)
    try:
        accumulator.on_tool_call_ready(call)
        assert engine.entered.wait(timeout=10)
        cancelled['aborted'] = True
        assert accumulator.inject_into_cache(cancelled) == 0
        assert not cancelled['_tool_result_cache']
        # The first engine remains blocked while the other owner finishes.
        engine.gate = None
        row, _ = dispatch(other, args, streaming=True)
        assert row['status'] == 'done' and row['cacheSource'] == 'prefetch'
        assert 'en-US' in row['results'][0]['title']
    finally:
        blocked.set()
        accumulator.close(wait=True)
    assert not cancelled['_tool_result_cache']
    assert not any(row.get('_speculativePresentation') for row in cancelled['toolRounds'])
    assert sorted(item['mkt'] for item in engine) == ['en-US', 'zh-CN']


def test_search_refusal_is_deferred_to_ordinary_dispatch(engine):
    from lib.tools.search import WEB_SEARCH_MAX_QUERY_CHARS

    task = make_task(401, {'uiLang': 'zh', 'autoApply': True})
    args = {'query': 'x' * (WEB_SEARCH_MAX_QUERY_CHARS + 1), 'vertical': 'off'}
    call = {'id': 'refused-search', 'type': 'function', 'function': {
        'name': 'web_search', 'arguments': json.dumps(args)}}
    assistant = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
    accumulator = build_stream_accumulator(task, SimpleNamespace(tool_round_num=0),
                                           task['config'], 0, False)
    try:
        accumulator.on_tool_call_ready(call)
        assert accumulator.submitted_count == 1
        assert accumulator.inject_into_cache(task) == 0
        assert not task['_tool_result_cache']
        parsed, _ = parse_tool_calls(assistant, task, round_num=0,
            tool_round_num=accumulator.tool_round_num, project_enabled=False,
            early_announced=accumulator.announced_tc_map)
        messages = [assistant]
        execute_tool_pipeline(task, parsed, cfg=task['config'], project_path=None,
            project_enabled=False, tool_list=[build_search_tool()], messages=messages,
            all_search_results_text=[], round_num=0, model='test-model')
        assert 'at most' in messages[-1]['content']
        assert not engine
    finally:
        accumulator.close(wait=True)


@pytest.mark.parametrize('streaming', [False, True], ids=['ordinary', 'stream'])
@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_root_loop_delivers_the_conversation_language_to_search(
        engine, tmp_path, monkeypatch, streaming, batch):
    """Real task assembly and model/tool loop with only provider and HTTP seams replaced."""
    from importlib import import_module
    from lib.llm.stream_result import ProviderStreamResult, ProviderStreamState
    from lib.llm_dispatch import reset_dispatcher
    from tests.llm import test_llm_replay_scenarios as replay

    query = 'quasar calibration'
    args = ({'queries': [{'query': query}, {'query': 'quasar detector'}], 'vertical': 'off'}
            if batch else {'query': query, 'vertical': 'off'})
    calls = []

    def stream(body, *, on_tool_call_ready=None, on_content=None, **kwargs):
        calls.append(body)
        if len(calls) == 1:
            call = {'id': 'loop-search', 'type': 'function', 'function': {
                'name': 'web_search', 'arguments': json.dumps(args)}}
            if streaming:
                assert on_tool_call_ready is not None
                on_tool_call_ready(call)
            message = {'role': 'assistant', 'content': '', 'tool_calls': [call]}
            finish = 'tool_calls'
        else:
            assert len(calls) == 2
            message = {'role': 'assistant', 'content': 'Search complete.'}
            finish = 'stop'
            if on_content:
                on_content(message['content'])
        return ProviderStreamResult(message=message,
            compatibility_finish_reason=finish, provider_finish_reason=finish,
            saw_done=True, saw_finish_reason=True, usage={'prompt_tokens': 3,
            'completion_tokens': 2, 'total_tokens': 5}, state=ProviderStreamState.PROVIDER_FINISHED)

    def forbidden(*args, **kwargs):
        pytest.fail('unexpected provider transport')

    def install(*args, **kwargs):
        monkeypatch.setattr('lib.llm.stream_chat', stream)
        monkeypatch.setattr('lib.llm.astream.async_stream_chat', forbidden)
        monkeypatch.setattr(import_module('lib.llm.chat'), 'chat', forbidden)
        monkeypatch.setattr('lib.llm.chat', forbidden)
        return 'controlled-provider'

    monkeypatch.setattr(replay, '_install_transport', install)
    try:
        run = replay._run_loop_scenario('search-language-loop', tmp_path=tmp_path,
            monkeypatch=monkeypatch, user_prompt='Find quasar calibration evidence.',
            config_overrides={'uiLang': 'zh', 'searchMode': 'multi'})
        assert len(calls) == 2
        assert len(engine) == (2 if batch else 1)
        assert {(item['mkt'], item['setlang']) for item in engine} == {('zh-CN', 'zh-hans')}
        row = next(row for row in run['task']['toolRounds'] if row.get('toolName') == 'web_search')
        assert row['status'] == 'done'
        if streaming:
            assert row.get('cacheSource') == 'prefetch'
    finally:
        reset_dispatcher()


def test_unconfigured_ui_language_preserves_the_existing_search_config(engine, monkeypatch):
    from tofu_search import config as search_config

    monkeypatch.setattr(search_config, '_global_config',
                        search_config.SearchConfig(search_language='fr'))
    args = {'query': 'quasar calibration', 'vertical': 'off'}
    for streaming in (False, True):
        task = make_task(501, {}, attempt='stream' if streaming else 'ordinary')
        row, _ = dispatch(task, args, streaming=streaming)
        assert row['status'] == 'done'
    assert engine.contexts == [('quasar calibration', None)] * 2
    assert [(item['mkt'], item['setlang']) for item in engine] == [
        ('fr-FR', 'fr'), ('fr-FR', 'fr')]
