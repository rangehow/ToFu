"""Search handler receipts, projected through the actual conversation renderer.

The provider inputs below are synthetic and hermetic, not a historical incident.
The production diagnostic assembler and tool handler produce the receipts.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
from types import SimpleNamespace

import pytest

from tests._jsdom import JS_DIR, run_harness

pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]


class SearchRows(list):
    pass


def _search_rows(*, with_result):
    from tofu_search.search.diagnostics import attach_search_diagnostics

    rows = SearchRows([{
        'title': 'Verified synthetic result',
        'url': 'https://example.test/source',
        'source': 'Google',
        'snippet': 'A synthetic result.',
    }] if with_result else [])
    attach_search_diagnostics(
        rows, query='synthetic', engines_run=['Google', 'Bing', 'Brave', 'SearXNG'],
        engine_counts={'Google': 1} if with_result else {},
        engine_errors={
            'Bing': 'HTTP 429 for https://example.test/?token=DO_NOT_DISPLAY',
            'Brave': 'HTTP 403 forbidden',
        },
        engine_error_facts={}, engine_empty=[], engine_unavailable={'SearXNG': 'circuit_open'},
        engine_warnings={}, engine_unrelated={}, deadline_hit=False, deadline_secs=0,
        constraint_scopes=[], constraint_rejected=0, unverified=[],
        unverified_preview=[], irrelevant_urls=[], fallback_attempts=[],
    )
    return rows


def _receipt(monkeypatch, rows):
    from lib.tasks_pkg.handlers.search import _handlers

    diag = getattr(rows, '_search_diag', None)
    backend = SimpleNamespace(_web_search_one=lambda *args, **kwargs: (rows, diag, None, None))
    monkeypatch.setattr(_handlers, '_load_search_backend', lambda: (backend, lambda *a, **k: ''))
    events = []
    monkeypatch.setattr(_handlers, 'append_event', lambda _task, event: events.append(dict(event)))
    round_entry = {'toolName': 'web_search', 'query': 'synthetic', 'roundNum': 1}
    _handlers._handle_web_search(
        {'id': 'synthetic-search', 'lastUserQuery': 'synthetic'}, {}, 'web_search', 'call',
        {'query': 'synthetic', 'vertical': 'off'}, 1, round_entry, {}, str(ROOT), False,
    )
    event = next(event for event in events if event.get('type') == 'tool_result')
    assert event['results'] == round_entry['results']
    assert event.get('searchDiag') == round_entry.get('searchDiag')
    return round_entry


def test_real_search_receipt_to_projected_user_view(monkeypatch):
    """A partial failure cannot invent empty sources or hide alongside results."""
    empty = _receipt(monkeypatch, _search_rows(with_result=False))
    mixed = _receipt(monkeypatch, _search_rows(with_result=True))
    unknown = _receipt(monkeypatch, SearchRows())
    assert empty['searchDiag']['reason'] == 'partial_network_error'
    assert empty['searchDiag']['engine_empty'] == []
    assert empty['searchDiag']['engine_unavailable'] == {'SearXNG': 'circuit_open'}
    assert mixed['searchDiag']['engine_ok'] == ['Google']
    assert 'searchDiag' not in unknown

    body = r'''
const fs = require('fs');
const path = require('path');
const { setup } = require(process.env.JSDOM_HARNESS);
let messages = {};
function translate(key, params) {
  return (messages[key] || key).replace(/\{([A-Za-z0-9_]+)\}/g, (_, name) => String(params?.[name] ?? ''));
}
const { document, check, report } = setup({
  root: process.argv[3], html: '<!DOCTYPE html><body></body>',
  targets: [process.argv[2]],
  globals: { _featureFlags: { debug_mode: false }, projectState: { extraRoots: [] }, t: translate },
});
const receipts = __RECEIPTS__;
function view(round) {
  const host = document.createElement('div');
  host.innerHTML = _renderUnifiedToolLine(round, false);
  return host;
}
for (const language of ['en', 'zh']) {
  messages = JSON.parse(fs.readFileSync(path.join(process.argv[3], 'frontend/src/i18n/locales', language + '.json')));
  const partial = view(receipts.empty);
  const mixed = view(receipts.mixed);
  const unknown = view(receipts.unknown);
  const p = partial.textContent.replace(/\s+/g, ' ');
  const m = mixed.textContent.replace(/\s+/g, ' ');
  const u = unknown.textContent.replace(/\s+/g, ' ');
  console.log('BEHAVIOR ' + language + ' partial=' + p + ' | mixed=' + m + ' | unknown=' + u);
  check(language + '_partial_shows_individual_failure_and_unavailable',
    p.includes('Bing') && p.includes('Brave') && p.includes('SearXNG'));
  check(language + '_partial_does_not_invent_others_empty',
    !/other engines returned no matches|其余.*无匹配|全部.*无匹配/i.test(p));
  check(language + '_mixed_keeps_result_and_failed_source_visible',
    m.includes('Verified synthetic result') && m.includes('Bing')
    && (language === 'zh' ? m.includes('1 条结果') : m.includes('1 result')));
  check(language + '_unknown_is_not_a_clean_search',
    language === 'en' ? /unknown|unconfirmed|not recorded/i.test(u) : /未知|未确认|未记录/.test(u));
  check(language + '_provider_secrets_not_displayed', !p.includes('DO_NOT_DISPLAY') && !m.includes('DO_NOT_DISPLAY')
    && !p.includes('429') && !p.includes('403'));
  const link = mixed.querySelector('a[href="https://example.test/source"]');
  check(language + '_source_link_retained', Boolean(link) && link.rel.includes('noopener'));
}
report();
'''.replace('__RECEIPTS__', json.dumps({'empty': empty, 'mixed': mixed, 'unknown': unknown}))
    run_harness(target_js=os.path.join(JS_DIR, 'ui', 'tool_rounds.js'),
                body_js=body, expect_pass=12, label='search receipt to view')


def test_canonical_recovery_receipt_reaches_visible_sources(monkeypatch):
    """Real search + handler + browser renderer; only upstream engines are fake."""
    import threading
    import requests
    from lib.tasks_pkg.handlers.search import _core, _handlers
    from tofu_search import SearchConfig
    from tofu_search.search import _common, orchestrator

    now = [1000.0]
    real_time = _common.time
    monkeypatch.setattr(_common, 'time', SimpleNamespace(
        time=lambda: now[0], monotonic=real_time.monotonic, sleep=real_time.sleep))
    circuit = _common._EngineCircuit()
    monkeypatch.setattr(_common, 'engine_circuit', circuit)
    monkeypatch.setattr(_common.host_throttle, 'wait', lambda *args, **kwargs: 0)
    for _ in range(circuit.FAIL_THRESHOLD):
        circuit.record_failure('Marginalia')
    now[0] += circuit.COOLDOWN + 1
    started, release, settled = threading.Event(), threading.Event(), threading.Event()
    row = {'url': 'https://example.test/source', 'title': 'Quasar latency guide',
           'snippet': 'Quasar latency measurements', 'source': 'Bing'}

    def envelope(name, get):
        def engine(query, n=6, freshness=''):
            return _common.http_search_get(
                name=name, url='https://fixture.invalid/search', params={}, query=query,
                parser=lambda response: [dict(row)], max_results=n, request_get=get)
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
        return [dict(row)]
    def timeout(*args):
        raise requests.ReadTimeout('credential=DO_NOT_DISPLAY')

    monkeypatch.setattr(orchestrator, 'search_marginalia', probing)
    monkeypatch.setattr(orchestrator, 'search_ddg_html', envelope('DDG-HTML', status(403)))
    monkeypatch.setattr(orchestrator, 'search_brave', envelope('Brave', status(429)))
    monkeypatch.setattr(orchestrator, 'search_searxng', timeout)
    monkeypatch.setattr(orchestrator, 'search_ddg_api', lambda *args: [])
    monkeypatch.setattr(orchestrator, 'search_bing', healthy)
    monkeypatch.setattr(orchestrator, 'xhs_search_available', lambda: False)
    config = SearchConfig(requests_transport=lambda *args, **kwargs: None,
                          min_request_interval_ms=0, search_deadline_secs=5)
    perform = orchestrator.perform_web_search
    def search(query, **kwargs):
        return perform(query, engines=['Bing', 'Marginalia', 'DDG-HTML', 'Brave', 'DDG-API', 'SearXNG'],
                       fetch_pages=False, filter_pages=False, rerank=False, deepen=False, config=config)
    monkeypatch.setattr(_core, 'perform_web_search', search)
    events = []
    monkeypatch.setattr(_handlers, 'append_event', lambda task, event: events.append(dict(event)))
    task = {'id': 'controlled-recovery', '_userId': 17, 'lastUserQuery': 'quasar latency'}
    round_entry = {'toolName': 'web_search', 'query': 'quasar latency', 'roundNum': 1}
    try:
        _, _, is_search = _handlers._handle_web_search(
            task, {}, 'web_search', 'call', {'query': 'quasar latency', 'vertical': 'off'},
            1, round_entry, {}, str(ROOT), False)
        assert is_search and not settled.is_set()
        diag = round_entry['searchDiag']
        assert events[-1]['searchDiag'] == diag
        assert diag['engine_error_facts']['Brave'] == {'kind': 'http_status', 'status': 429}
        assert diag['engine_error_facts']['DDG-HTML'] == {'kind': 'http_status', 'status': 403}
        assert diag['engine_error_facts']['SearXNG'] == {'kind': 'timeout'}
        assert diag['engine_unavailable'] == {'Marginalia': 'recovery_pending'}
        assert diag['engine_empty'] == ['DDG-API'] and diag['engine_ok'] == ['Bing']
    finally:
        release.set()
        assert settled.wait(10)

    body = r'''
const fs = require('fs');
const path = require('path');
const { setup } = require(process.env.JSDOM_HARNESS);
let messages = {};
function t(key, params) {
  return (messages[key] || key).replace(/\{([A-Za-z0-9_]+)\}/g, (_, name) => String(params?.[name] ?? ''));
}
const { document, check, report } = setup({ root: process.argv[3],
  html: '<!DOCTYPE html><body></body>', targets: [process.argv[2]],
  globals: { _featureFlags: { debug_mode: false }, projectState: { extraRoots: [] }, t },
});
const round = __ROUND__;
for (const language of ['en', 'zh']) {
  messages = JSON.parse(fs.readFileSync(path.join(process.argv[3], 'frontend/src/i18n/locales', language + '.json')));
  const host = document.createElement('div');
  host.innerHTML = _renderUnifiedToolLine(round, false);
  const diagnostic = host.querySelector('.ptool-results-block > .ptool-search-diag');
  const text = diagnostic?.textContent || '';
  console.log('RECOVERY ' + language + ': ' + text.replace(/\s+/g, ' '));
  check(language + '_visible_evidence', Boolean(diagnostic) && text.includes('Bing')
    && text.includes('Brave') && text.includes('429') && text.includes('DDG-HTML') && text.includes('403')
    && text.includes('SearXNG') && text.includes(messages['err.k.timeout.chip'])
    && text.includes('DDG-API') && text.includes(messages['preview.noMatches'])
    && text.includes('Marginalia') && text.includes(messages['webSearch.recoveryPending']));
  check(language + '_summary_and_safe_result', text.includes(messages['webSearch.partial'])
    && !text.includes('DO_NOT_DISPLAY') && Boolean(host.querySelector('a[href="https://example.test/source"]')));
}
report();
'''.replace('__ROUND__', json.dumps(round_entry))
    run_harness(target_js=os.path.join(JS_DIR, 'ui', 'tool_rounds.js'),
                body_js=body, expect_pass=4, label='canonical recovery to view')
