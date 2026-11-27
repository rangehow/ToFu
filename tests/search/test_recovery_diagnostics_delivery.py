"""Real web_search handler delivers source-level recovery facts without network IO."""
import json
import threading
from types import SimpleNamespace

import pytest
import requests

from lib.tasks_pkg.handlers.search import _core, _handlers
from lib.tools.result_value import capture_result
from tofu_search import SearchConfig
from tofu_search.search import _common, orchestrator

pytestmark = pytest.mark.unit
QUERY = 'quasar latency'
ROW = {'url': 'https://docs.example/latency', 'title': 'Quasar latency guide',
       'snippet': 'Quasar latency measurements', 'source': 'fixture'}


def _handler(task, args, row):
    return _handlers._handle_web_search(
        task, {}, 'web_search', 'call', args, 1, row, {}, '', False)


def test_real_handler_formats_and_captures_live_recovery_snapshot(monkeypatch):
    now = [1000.0]
    real_time = _common.time
    monkeypatch.setattr(_common, 'time', SimpleNamespace(
        time=lambda: now[0], monotonic=real_time.monotonic, sleep=real_time.sleep))
    circuit = _common._EngineCircuit()
    monkeypatch.setattr(_common, 'engine_circuit', circuit)
    monkeypatch.setattr(_common.host_throttle, 'wait', lambda *a, **kw: 0)
    for _ in range(circuit.FAIL_THRESHOLD):
        circuit.record_failure('Marginalia')
    now[0] += circuit.COOLDOWN + 1
    started, release, settled = threading.Event(), threading.Event(), threading.Event()

    def envelope(name, get):
        def engine(query, n=6, freshness=''):
            return _common.http_search_get(
                name=name, url='https://fixture.invalid/search', params={}, query=query,
                parser=lambda response: [dict(ROW)], max_results=n, request_get=get)
        return engine

    def probe_request(*args, **kwargs):
        started.set()
        assert release.wait(10)
        return SimpleNamespace(status_code=200, text='ok', headers={})
    probe = envelope('Marginalia', probe_request)
    def probing(*args):
        try:
            return probe(*args)
        finally:
            settled.set()
    def status(code):
        return lambda *a, **kw: SimpleNamespace(status_code=code, text='', headers={})
    def healthy(*args):
        assert started.wait(10)
        return [dict(ROW)]

    monkeypatch.setattr(orchestrator, 'search_marginalia', probing)
    monkeypatch.setattr(orchestrator, 'search_ddg_html', envelope('DDG-HTML', status(202)))
    monkeypatch.setattr(orchestrator, 'search_brave', envelope('Brave', status(429)))
    monkeypatch.setattr(orchestrator, 'search_ddg_api', lambda *a: [])
    monkeypatch.setattr(orchestrator, 'search_bing', healthy)
    monkeypatch.setattr(orchestrator, 'xhs_search_available', lambda: False)
    cfg = SearchConfig(requests_transport=lambda *a, **kw: None,
                       min_request_interval_ms=0, search_deadline_secs=5)
    perform = orchestrator.perform_web_search
    def search(query, **kwargs):
        return perform(query, engines=['Bing', 'Marginalia', 'DDG-HTML', 'Brave', 'DDG-API'],
                       fetch_pages=False, filter_pages=False, rerank=False, deepen=False,
                       config=cfg)
    monkeypatch.setattr(_core, 'perform_web_search', search)
    events = []
    monkeypatch.setattr(_handlers, 'append_event', lambda task, event: events.append(event))
    task = {'id': 'controlled-recovery', '_userId': 17, 'lastUserQuery': QUERY}
    row = {}
    try:
        _, content, is_search = _handler(task, {'query': QUERY, 'vertical': 'off'}, row)
        assert is_search and not settled.is_set()
        assert row['searchDiag']['engine_unavailable'] == {'Marginalia': 'recovery_pending'}
        assert events[-1]['searchDiag'] == row['searchDiag']
        assert 'Marginalia=recovery_pending' in content
        assert 'DDG-HTML=HTTP 202' in content and 'Brave=HTTP 429' in content
        assert 'empty=DDG-API' in content and 'result-bearing engines=Bing' in content
        original = json.loads(capture_result(content).text())['observations'][0]
        assert original['diagnostics']['engine_unavailable'] == {'Marginalia': 'recovery_pending'}
        assert original['diagnostics']['engine_error_facts'] == {
            'DDG-HTML': {'kind': 'http_status', 'status': 202},
            'Brave': {'kind': 'http_status', 'status': 429}}
        assert [item['url'] for item in original['results']] == [ROW['url']]
    finally:
        release.set()
        assert settled.wait(10)
    assert not circuit.last_call_failed('Marginalia')


def test_real_batch_keeps_each_querys_source_errors_and_one_success(monkeypatch):
    monkeypatch.setattr(_common, 'engine_circuit', _common._EngineCircuit())
    def failed(code, name):
        def engine(*args):
            raise requests.HTTPError(f'{name} returned HTTP {code}')
        return engine
    monkeypatch.setattr(orchestrator, 'search_ddg_html', failed(202, 'DDG-HTML'))
    monkeypatch.setattr(orchestrator, 'search_brave', failed(429, 'Brave'))
    monkeypatch.setattr(orchestrator, 'search_bing',
                        lambda query, *args: [dict(ROW)] if query.endswith('alpha') else [])
    monkeypatch.setattr(orchestrator, 'xhs_search_available', lambda: False)
    monkeypatch.setattr(_core, 'withheld_browser_notice', lambda: '')
    cfg = SearchConfig(search_deadline_secs=5)
    perform = orchestrator.perform_web_search
    def search(query, **kwargs):
        return perform(query, engines=['Bing', 'DDG-HTML', 'Brave'], fetch_pages=False,
                       filter_pages=False, rerank=False, deepen=False, config=cfg)
    monkeypatch.setattr(_core, 'perform_web_search', search)
    monkeypatch.setattr(_handlers, 'append_event', lambda *args: None)
    task = {'id': 'controlled-batch', '_userId': 17, 'lastUserQuery': QUERY, 'aborted': False}
    queries = [QUERY + ' alpha', QUERY + ' beta']
    row = {}
    _, content, is_search = _handler(task, {'queries': queries, 'vertical': 'off'}, row)
    assert is_search and len(row['searchDiags']) == 2
    originals = json.loads(capture_result(content).text())['observations']
    assert [item['query'] for item in originals] == queries
    for item in originals:
        assert item['diagnostics']['engine_error_facts'] == {
            'DDG-HTML': {'kind': 'http_status', 'status': 202},
            'Brave': {'kind': 'http_status', 'status': 429}}
        assert f"=== Search: {item['query']} ===" in content
    assert [len(item['results']) for item in originals] == [1, 0]
    assert content.count('DDG-HTML=HTTP 202') == content.count('Brave=HTTP 429') == 2
