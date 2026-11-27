"""Search recovery observations describe received facts, not guessed breaker states.

All engine IO is fake. Events control completion; the search and formatter are
real public entry points. No search reaches the network.
"""

import threading
from concurrent.futures import wait
from types import SimpleNamespace

import pytest
import requests

from tofu_search import SearchConfig, perform_web_search
from tofu_search.search import _common, orchestrator
from tofu_search.search.format import format_search_for_tool_response

pytestmark = pytest.mark.unit
QUERY = 'quasar latency'
ROW = {'url': 'https://docs.example/latency', 'title': 'Quasar latency guide',
       'snippet': 'Quasar latency measurements', 'source': 'fixture'}
PROBE_ROW = {'url': 'https://probe.example/latency', 'title': 'Quasar latency notes',
             'snippet': 'Quasar latency evidence', 'source': 'fixture'}


@pytest.fixture
def rig(monkeypatch):
    clock = [1000.0]
    real_time = _common.time
    monkeypatch.setattr(_common, 'time', SimpleNamespace(
        time=lambda: clock[0], monotonic=real_time.monotonic, sleep=real_time.sleep))
    circuit = _common._EngineCircuit()
    monkeypatch.setattr(_common, 'engine_circuit', circuit)
    monkeypatch.setattr(_common.host_throttle, 'wait', lambda *a, **kw: 0)
    monkeypatch.setattr(orchestrator, 'xhs_search_available', lambda: False)
    monkeypatch.setattr(orchestrator, 'search_via_browser', lambda *a, **kw: [])
    cfg = SearchConfig(requests_transport=lambda *a, **kw: None,
                       min_request_interval_ms=0, search_deadline_secs=5)

    def search(*names):
        return perform_web_search(QUERY, engines=list(names), fetch_pages=False,
                                  filter_pages=False, rerank=False, deepen=False,
                                  config=cfg)

    def trip(name):
        for _ in range(circuit.FAIL_THRESHOLD):
            circuit.record_failure(name)
        assert circuit.is_open(name)

    def cool():
        clock[0] += circuit.COOLDOWN + 1

    def envelope(name, request, parser=lambda resp: [dict(PROBE_ROW)]):
        def engine(query, n=6, freshness=''):
            return _common.http_search_get(
                name=name, url='https://fixture.invalid/search', params={'q': query},
                query=query, parser=parser, max_results=n, request_get=request)
        return engine

    return SimpleNamespace(circuit=circuit, search=search, trip=trip, cool=cool,
                           envelope=envelope, monkeypatch=monkeypatch)


def _ok():
    return SimpleNamespace(status_code=200, text='ok', headers={})


@pytest.mark.parametrize('outcome', ['success', 'timeout'])
def test_inflight_recovery_is_not_open_and_later_settles(rig, outcome):
    started, release, settled = threading.Event(), threading.Event(), threading.Event()
    rig.trip('Marginalia')
    rig.cool()
    assert not rig.circuit.is_open('Marginalia')

    def request(*args, **kwargs):
        started.set()
        assert release.wait(10), 'test did not release probe'
        if outcome == 'timeout':
            raise requests.ReadTimeout('controlled timeout')
        return _ok()

    engine = rig.envelope('Marginalia', request)
    def probing(*args):
        try:
            return engine(*args)
        finally:
            settled.set()

    def healthy(*args):
        assert started.wait(10), 'probe did not start'
        return [dict(ROW)]

    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', probing)
    rig.monkeypatch.setattr(orchestrator, 'search_brave', healthy)
    try:
        result = rig.search('Brave', 'Marginalia')
        assert [row['url'] for row in result] == [ROW['url']]
        assert not settled.is_set()
        assert not rig.circuit.is_open('Marginalia')
        assert result._search_diag['engine_unavailable']['Marginalia'] == 'recovery_pending'
        assert 'Marginalia=recovery_pending' in format_search_for_tool_response(result)
    finally:
        release.set()
        assert settled.wait(10), 'probe failed to settle'

    assert rig.circuit.is_open('Marginalia') is (outcome == 'timeout')
    assert rig.circuit.last_call_failed('Marginalia') is (outcome == 'timeout')
    # The receipt remains an as-of-return observation, not a live mutable view.
    assert result._search_diag['engine_unavailable']['Marginalia'] == 'recovery_pending'

    later = rig.search('Marginalia')
    if outcome == 'timeout':
        assert later == []
        assert later._search_diag['engine_unavailable']['Marginalia'] == 'circuit_open'
    else:
        assert [row['url'] for row in later] == [PROBE_ROW['url']]
        assert later._search_diag['engine_unavailable'] == {}


def test_open_breaker_is_reported_only_when_request_really_skips(rig):
    called = []
    rig.trip('Marginalia')
    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', rig.envelope(
        'Marginalia', lambda *a, **kw: called.append(1) or _ok()))
    result = rig.search('Marginalia')
    assert not called and not result
    assert result._search_diag['engine_unavailable'] == {'Marginalia': 'circuit_open'}
    assert result._search_diag['engine_empty'] == []
    assert 'Marginalia=circuit_open' in format_search_for_tool_response(result)


def test_completed_probe_is_not_lost_when_healthy_future_is_consumed_first(rig):
    # Both futures are complete when the iterator yields the awaited one first,
    # an ordering permitted by as_completed. The probe is already received.
    rig.circuit.record_failure('Marginalia')
    rig.monkeypatch.setattr(orchestrator, 'search_brave', lambda *a: [dict(ROW)])
    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', lambda *a: [dict(PROBE_ROW)])

    def completed_healthy_first(futures, timeout):
        done, pending = wait(futures, timeout=timeout)
        assert not pending
        yield next(fut for fut in done if fut.result()[0]['url'] == ROW['url'])
        yield next(fut for fut in done if fut.result()[0]['url'] == PROBE_ROW['url'])

    rig.monkeypatch.setattr(orchestrator, 'as_completed', completed_healthy_first)
    result = rig.search('Brave', 'Marginalia')
    assert {row['url'] for row in result} == {ROW['url'], PROBE_ROW['url']}
    assert set(result._search_diag['engine_ok']) == {'Brave', 'Marginalia'}
    assert result._search_diag['engine_unavailable'] == {}


def test_202_429_timeout_empty_and_one_success_are_distinct_in_model_output(rig):
    def status(code):
        return rig.envelope('DDG-HTML' if code == 202 else 'Brave',
                            lambda *a, **kw: SimpleNamespace(status_code=code, text='', headers={}))

    rig.monkeypatch.setattr(orchestrator, 'search_ddg_html', status(202))
    rig.monkeypatch.setattr(orchestrator, 'search_brave', status(429))
    def timeout(*args):
        raise requests.ReadTimeout('controlled timeout')
    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', timeout)
    rig.monkeypatch.setattr(orchestrator, 'search_ddg_api', lambda *a: [])
    rig.monkeypatch.setattr(orchestrator, 'search_bing', lambda *a: [dict(ROW)])
    result = rig.search('DDG-HTML', 'Brave', 'Marginalia', 'DDG-API', 'Bing')
    diag = result._search_diag
    assert [row['url'] for row in result] == [ROW['url']]
    assert set(diag['engine_errors']) == {'DDG-HTML', 'Brave', 'Marginalia'}
    assert diag['engine_empty'] == ['DDG-API']
    assert diag['engine_ok'] == ['Bing']
    text = format_search_for_tool_response(result)
    assert 'DDG-HTML=HTTP 202' in text
    assert 'Brave=HTTP 429' in text
    assert 'Marginalia=timeout' in text
    assert 'empty=DDG-API' in text


def test_clean_vacuum_does_not_imply_an_outage(rig):
    rig.monkeypatch.setattr(orchestrator, 'search_ddg_api', lambda *a: [])
    result = rig.search('DDG-API')
    assert not result
    assert result._search_diag['reason'] == 'no_matches'
    assert result._search_diag['engine_empty'] == ['DDG-API']
    assert not result._search_diag['engine_errors']
    assert 'does not prove absence' in format_search_for_tool_response(result)


def test_completed_probe_failure_is_not_lost_at_wave_boundary(rig):
    rig.circuit.record_failure('Marginalia')
    rig.monkeypatch.setattr(orchestrator, 'search_brave', lambda *a: [dict(ROW)])
    def failed(*args):
        raise requests.ReadTimeout('controlled timeout')
    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', failed)

    def completed_healthy_first(futures, timeout):
        _, pending = wait(futures, timeout=timeout)
        assert not pending
        yield next(iter(futures))

    rig.monkeypatch.setattr(orchestrator, 'as_completed', completed_healthy_first)
    result = rig.search('Brave', 'Marginalia')
    assert len(result) == 1
    assert result._search_diag['engine_errors']['Marginalia'] == 'controlled timeout'
    assert result._search_diag['engine_error_facts']['Marginalia'] == {'kind': 'timeout'}
    assert 'Marginalia' not in result._search_diag['engine_unavailable']


def test_queued_probe_cancelled_before_start_is_not_reported_open(rig):
    from concurrent.futures import Future

    queued = Future()
    original_submit = orchestrator.submit_with_provider_context
    def probe(*args):
        pytest.fail('a cancelled queued probe must not execute')
    def submit(pool, fn, *args):
        if fn is probe:
            return queued
        return original_submit(pool, fn, *args)
    rig.circuit.record_failure('Marginalia')
    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', probe)
    rig.monkeypatch.setattr(orchestrator, 'search_brave', lambda *a: [dict(ROW)])
    rig.monkeypatch.setattr(orchestrator, 'submit_with_provider_context', submit)
    result = rig.search('Brave', 'Marginalia')
    assert queued.cancelled()
    assert result._search_diag['engine_unavailable'] == {'Marginalia': 'recovery_cancelled'}
    assert not rig.circuit.is_open('Marginalia')
    assert 'Marginalia=recovery_cancelled' in format_search_for_tool_response(result)


def test_concurrent_recoveries_preserve_each_query_without_claiming_singleflight(rig):
    from concurrent.futures import ThreadPoolExecutor

    rig.trip('Marginalia')
    rig.cool()
    started = threading.Condition()
    release = threading.Event()
    seen, settled = [], []
    def request(url, **kwargs):
        with started:
            seen.append(kwargs['params']['q'])
            started.notify_all()
        assert release.wait(10)
        return _ok()
    engine = rig.envelope('Marginalia', request)
    def probe(*args):
        try:
            return engine(*args)
        finally:
            with started:
                settled.append(args[0])
                started.notify_all()
    def healthy(query, *args):
        with started:
            assert started.wait_for(lambda: len(seen) == 2, timeout=10)
        return [dict(ROW, title=query + ' guide', snippet=query + ' measurements')]
    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', probe)
    rig.monkeypatch.setattr(orchestrator, 'search_brave', healthy)
    cfg = SearchConfig(requests_transport=lambda *a, **kw: None,
                       min_request_interval_ms=0, search_deadline_secs=5)
    queries = ['quasar latency alpha', 'quasar latency beta']
    def search(query):
        return perform_web_search(query, engines=['Brave', 'Marginalia'], fetch_pages=False,
                                  filter_pages=False, rerank=False, deepen=False, config=cfg)
    try:
        with ThreadPoolExecutor(max_workers=2) as pool:
            results = list(pool.map(search, queries))
        assert sorted(seen) == sorted(queries)
        for query, result in zip(queries, results, strict=True):
            assert len(result) == 1 and result[0]['title'] == query + ' guide'
            assert result._search_diag['engine_unavailable'] == {'Marginalia': 'recovery_pending'}
    finally:
        release.set()
        with started:
            assert started.wait_for(lambda: len(settled) == 2, timeout=10)
    assert not rig.circuit.last_call_failed('Marginalia')


def test_all_upstream_errors_are_not_diagnosed_as_global_routing_failure(rig):
    def error(code, name):
        return rig.envelope(name, lambda *a, **kw: SimpleNamespace(
            status_code=code, text='', headers={}))
    rig.monkeypatch.setattr(orchestrator, 'search_ddg_html', error(202, 'DDG-HTML'))
    rig.monkeypatch.setattr(orchestrator, 'search_brave', error(429, 'Brave'))
    result = rig.search('DDG-HTML', 'Brave')
    assert not result and result._search_diag['reason'] == 'network_error'  # old client enum
    text = format_search_for_tool_response(result)
    assert 'DDG-HTML=HTTP 202' in text and 'Brave=HTTP 429' in text
    assert 'do not establish a general Internet connectivity failure' in text
    assert 'limited internet connectivity' not in text.lower()


def test_formatter_never_exposes_arbitrary_error_details():
    result = []
    diag = {'reason': 'partial_network_error', 'reason_detail': 'partial',
            'engine_errors': {'Brave': 'PRIVATE_CREDENTIAL'},
            'engine_error_facts': {'Brave': {'kind': 'error', 'detail': 'PRIVATE_CREDENTIAL'}},
            'engine_unavailable': {'Bing': 'PRIVATE_CREDENTIAL'}}
    text = format_search_for_tool_response(result, diag)
    assert 'PRIVATE_CREDENTIAL' not in text
    assert 'Brave=error' in text and 'Bing=unavailable' in text


def test_completed_http_200_empty_is_a_successful_recovery(rig):
    rig.trip('Marginalia')
    rig.cool()
    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', rig.envelope(
        'Marginalia', lambda *a, **kw: _ok(), parser=lambda response: []))
    result = rig.search('Marginalia')
    assert not result and result._search_diag['reason'] == 'no_matches'
    assert result._search_diag['engine_empty'] == ['Marginalia']
    assert not result._search_diag['engine_unavailable']
    assert not result._search_diag['engine_errors']
    assert not rig.circuit.last_call_failed('Marginalia')


def test_awaited_recovery_429_is_an_observed_failure_and_reopens_breaker(rig):
    rig.trip('Marginalia')
    rig.cool()
    calls = []
    def rejected(*args, **kwargs):
        calls.append(1)
        return SimpleNamespace(status_code=429, text='', headers={})
    rig.monkeypatch.setattr(orchestrator, 'search_marginalia', rig.envelope(
        'Marginalia', rejected))
    result = rig.search('Marginalia')
    assert not result and calls == [1]
    assert result._search_diag['engine_error_facts']['Marginalia'] == {
        'kind': 'http_status', 'status': 429}
    assert not result._search_diag['engine_empty']
    assert rig.circuit.is_open('Marginalia')
    skipped = rig.search('Marginalia')
    assert calls == [1] and skipped._search_diag['engine_unavailable'] == {
        'Marginalia': 'circuit_open'}


@pytest.mark.parametrize('final_status', [202, 403, 429])
def test_ddg_202_uses_only_the_existing_lite_endpoint_and_preserves_final_status(rig, final_status):
    from tofu_search.search.engines import ddg

    replies = iter([202, final_status])
    calls = []
    def get(url, **kwargs):
        calls.append((url, dict(kwargs['params']), kwargs['deadline']))
        return SimpleNamespace(status_code=next(replies), text='', headers={})
    rig.monkeypatch.setattr(ddg, '_search_http2_get', get)
    result = rig.search('DDG-HTML')
    assert not result
    assert [call[0] for call in calls] == [
        'https://html.duckduckgo.com/html/', 'https://lite.duckduckgo.com/lite/']
    assert all(call[1] == {'q': QUERY} for call in calls)
    assert calls[0][2] == calls[1][2]
    assert result._search_diag['engine_error_facts']['DDG-HTML'] == {
        'kind': 'http_status', 'status': final_status}
    assert not result._search_diag['engine_empty']
    assert f'DDG-HTML=HTTP {final_status}' in format_search_for_tool_response(result)
