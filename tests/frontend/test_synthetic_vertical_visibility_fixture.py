"""Offline observation fixture for vertical search through Paper Q&A.

This deliberately measures current output rather than treating omissions or
limits as desired product behavior.  It uses the real retained tool renderer,
typed search presenter, Paper event/paint entry, replay gate and action registry;
The jsdom test does not measure layout.  A separate offline Chromium test uses
real focus/keyboard and clipping geometry when the local browser is available.
Run with the command given in the task result; no server or user data is needed.
"""
from __future__ import annotations

import os
from pathlib import Path
import subprocess

import pytest


ROOT = Path(__file__).resolve().parents[2]


_JAVASCRIPT = r'''
'use strict';
const fs = require('fs');
const root = process.argv[1];
// No request, including loopback, is permitted in this synthetic fixture.
let networkAttempts = 0;
const denyNetwork = () => { networkAttempts++; throw new Error('network forbidden'); };
for (const name of ['node:http', 'node:https']) {
  const mod = require(name); mod.request = denyNetwork; mod.get = denyNetwork;
}
const net = require('node:net');
net.connect = denyNetwork; net.createConnection = denyNetwork;
net.Socket.prototype.connect = denyNetwork;
const dns = require('node:dns');
dns.lookup = denyNetwork; dns.resolve = denyNetwork;
const dgram = require('node:dgram'); dgram.createSocket = denyNetwork;
global.fetch = denyNetwork;
const { setup } = require(root + '/tests/_jsdom_harness.js');
const messages = {
  'toolSearch.verticalLimit': 'Additional vertical results omitted from this bounded view.',
  'webSearch.results': '{n} result{s}',
};
const t = (key, args) => (messages[key] || key).replace(/\{(\w+)\}/g,
  (match, name) => args && Object.hasOwn(args, name) ? String(args[name]) : match);
const dom = setup({
  root,
  html: '<!doctype html><body><div id="chatInner"></div><div id="paperQAMessages"></div></body>',
  targets: [process.argv[2], process.argv[3], process.argv[4], process.argv[5]],
  globals: { t, fetch: denyNetwork, _featureFlags: {debug_mode: false},
    projectState: {extraRoots: []}, _convRenderFingerprint: () => 0,
    conversations: [], activeConvId: null },
});
const win = dom.window;
const doc = dom.document;
const check = dom.check;
const report = dom.report;
win.WebSocket = denyNetwork;
win.XMLHttpRequest = denyNetwork;
win.renderToolRoundsHTML = global.renderToolRoundsHTML;
const uninstallActions = installActionRegistry(() => undefined);
for (const path of [process.argv[6], process.argv[7]]) {
  const style = doc.createElement('style');
  style.textContent = fs.readFileSync(path, 'utf8');
  doc.head.appendChild(style);
}

function item(id) {
  return {title: 'fixture-item-' + id, url: 'https://fixture.invalid/' + id};
}
function record(domain, items, sources = []) {
  return {domain, query: 'synthetic only', items, sources};
}
const engines = {
  alpha: [{title: 'alpha one', url: 'https://fixture.invalid/alpha-1'},
    {title: 'alpha two', url: 'https://fixture.invalid/alpha-2'}],
  beta: [{title: 'beta one', url: 'https://fixture.invalid/beta-1'}],
};
const engineStress = {
  alpha: Array.from({length: 100}, (_, i) => item('engine-alpha-' + i)),
  beta: Array.from({length: 100}, (_, i) => item('engine-beta-' + i)),
};
const manyRecords = Array.from({length: 65}, (_, i) =>
  record('domain-' + String(i).padStart(2, '0'), [item('record-' + i)]));
const manyItems = Array.from({length: 513}, (_, i) => item('scan-' + i));
const thirteen = Array.from({length: 13}, (_, i) => item('card-' + i));
thirteen[0] = {title: '<synthetic>', url: 'javascript:fixture()'};
thirteen[1].upvotes = 1;
thirteen[1].source = 'first-origin';
const mixedRecords = [
  record('academic', thirteen, [{source: 'arxiv', identifier: 'a'},
    {source: 'hf', identifier: 'h'}, {source: 'arxiv', identifier: 'a'}]),
  record('academic', [{...thirteen[1], upvotes: 9, source: 'second-origin'}, null, 42, {}]),
  record('empty-domain', []),
];
const combinedSizes = [13, ...Array(52).fill(8), ...Array(12).fill(7)];
let combinedSerial = 0;
const combined = combinedSizes.map((size, i) => record('combined-' + i,
  Array.from({length: size}, () => item('combined-' + combinedSerial++)),
  [{source: 'combined-source-' + i, identifier: 'q-' + i}]));
const manySources = Array.from({length: 257}, (_, i) => ({
  source: 'sourcefixture-' + String(i).padStart(3, '0'), identifier: 'id-' + i,
}));
const manyEngines = Object.fromEntries(Array.from({length: 33}, (_, i) => [
  'engine-' + i, [item('engine-name-' + i)],
]));
const manyEngineUrls = {only: Array.from({length: 513}, (_, i) => item('engine-url-' + i))};
const cases = [
  {name: 'combined-65-513', records: combined, inputItems: 513},
  {name: 'combined-academic', records: combined.map(r => ({...r, domain: 'academic'})), inputItems: 513},
  {name: 'sources-257', records: [record('code', [item('source-result')], manySources)], inputItems: 1},
  {name: 'engines-33', records: [record('code', [item('engine-name-result')])], inputItems: 1, engines: manyEngines},
  {name: 'engine-513', records: [record('code', [item('engine-url-result')])], inputItems: 1, engines: manyEngineUrls},
  {name: 'records-65', records: manyRecords, inputItems: 65},
  {name: 'items-513', records: [record('code', manyItems)], inputItems: 513},
  {name: 'card-13', records: [record('academic', Array.from({length: 13}, (_, i) => item('thirteen-' + i)))], inputItems: 13},
  {name: 'card-13-mixed', records: mixedRecords, inputItems: 17},
  {name: 'empty-malformed', records: [record('empty-domain', []),
    record('malformed', [null, 42, '', {}, []])], inputItems: 5},
  {name: 'engine-200', records: [record('code', [item('engine-result')])], inputItems: 1, engines: engineStress},
];
const evidence = [];
const query = (host, selector) => host.querySelectorAll(selector).length;
function geometricCounts(nodes, clippers) {
  let partial = 0, full = 0;
  for (const node of nodes) {
    const rect = node.getBoundingClientRect();
    let top = rect.top, bottom = rect.bottom;
    for (const clip of clippers) {
      const box = clip.getBoundingClientRect();
      top = Math.max(top, box.top); bottom = Math.min(bottom, box.bottom);
    }
    if (rect.height > 0 && bottom > top) partial++;
    if (rect.height > 0 && top <= rect.top + .1 && bottom >= rect.bottom - .1) full++;
  }
  return {partial, full};
}
function snapshot(host) {
  const head = host.querySelector('.ptool-results-header');
  const block = host.querySelector('.ptool-results-block');
  const content = host.querySelector('.ptool-results-content');
  const engine = host.querySelector('.eb-section');
  const engineHead = host.querySelector('.eb-toggle');
  const engineContent = host.querySelector('.eb-content');
  return {
    allElements: query(host, '*'), cards: query(host, '.vertical-card'),
    rows: query(host, '.vertical-row'), moreLabels: [...host.querySelectorAll('.vertical-card-more')].map(e => ({text: e.textContent.trim(), tag: e.tagName, role: e.getAttribute('role'), tabindex: e.getAttribute('tabindex')})),
    sources: [...host.querySelectorAll('.vertical-card-sources')].map(e => e.textContent.trim().slice(0, 300)),
    sourceMarkers: (host.textContent.match(/sourcefixture-/g) || []).length,
    lastSourcePresent: host.textContent.includes('sourcefixture-256'),
    firstOriginPresent: host.textContent.includes('first-origin'),
    secondOriginPresent: host.textContent.includes('second-origin'),
    cardCounts: [...host.querySelectorAll('.vertical-card-count')].map(e => Number(e.textContent)),
    limitNotices: query(host, '.vertical-result-limit'), engines: query(host, '.eb-engine'),
    engineUrls: query(host, '.eb-url-item'), engineLimitNotices: query(host, '.eb-limit'),
    resultsAria: head && head.getAttribute('aria-expanded'),
    resultsClassOpen: !!block && block.classList.contains('expanded'),
    resultsOwnDisplay: content && win.getComputedStyle(content).display,
    resultsMaxHeight: content && win.getComputedStyle(content).maxHeight,
    resultsHeight: content && content.getBoundingClientRect().height,
    rowsGeometric: content && geometricCounts(host.querySelectorAll('.vertical-row'), [content]),
    engineAria: engineHead && engineHead.getAttribute('aria-expanded'),
    engineClassOpen: !!engine && engine.classList.contains('eb-expanded'),
    engineOwnDisplay: engineContent && win.getComputedStyle(engineContent).display,
    engineMaxHeight: engineContent && win.getComputedStyle(engineContent).maxHeight,
    engineHeight: engineContent && engineContent.getBoundingClientRect().height,
    engineScrollHeight: engineContent && engineContent.scrollHeight,
    engineUrlsGeometric: content && engineContent && geometricCounts(host.querySelectorAll('.eb-url-item'), [content, engineContent]),
  };
}
function key(target, value) {
  const event = new win.KeyboardEvent('keydown', {key: value, bubbles: true, cancelable: true});
  target.dispatchEvent(event);
  return event.defaultPrevented;
}
for (const spec of cases) {
  const recordCount = spec.records.length;
  const itemCount = spec.records.reduce((n, value) => n + value.items.length, 0);
  check(spec.name + ': exact input shape', itemCount === spec.inputItems &&
    (spec.name !== 'records-65' || recordCount === 65) &&
    (spec.name !== 'items-513' || itemCount === 513) &&
    (spec.name !== 'card-13-mixed' || thirteen.length === 13));
  const caseEngines = spec.engines || engines;
  const start = {seq: 0, type: 'tool_start', roundNum: 1, toolName: 'web_search',
    query: 'synthetic vertical', toolCallId: 'fixture-call'};
  const done = {seq: 1, type: 'tool_done', roundNum: 1, results: [],
    verticals: spec.records, engineBreakdown: caseEngines};
  const inputBefore = JSON.stringify({start, done});
  const live = {role: 'assistant', status: 'running', content: '', toolRounds: []};
  check(spec.name + ': Paper event projection', applyQAEvent(live, start) &&
    applyQAEvent(live, done) && live.toolRounds.length === 1 &&
    live.toolRounds[0].verticals === done.verticals && live.toolRounds[0].engineBreakdown === caseEngines);
  live.status = 'done';
  const renderStart = process.hrtime.bigint();
  const html = renderToolRoundsHTML(live.toolRounds, false);
  const renderMs = Number(process.hrtime.bigint() - renderStart) / 1e6;
  const host = doc.getElementById('chatInner');
  const mountStart = process.hrtime.bigint();
  host.innerHTML = html;
  const mountMs = Number(process.hrtime.bigint() - mountStart) / 1e6;
  const header = host.querySelector('.ptool-results-header');
  const engineButton = host.querySelector('.eb-toggle');
  check(spec.name + ': real renderer and disclosure semantics', !!header &&
    header.getAttribute('role') === 'button' && header.getAttribute('tabindex') === '0' &&
    !!engineButton && engineButton.tagName === 'BUTTON' &&
    header.hasAttribute('aria-expanded') && engineButton.hasAttribute('aria-expanded'));
  const initial = snapshot(host);
  const enterHandled = key(header, 'Enter');
  const outerOpen = snapshot(host);
  check(spec.name + ': Enter opens search and synchronizes aria', enterHandled &&
    outerOpen.resultsClassOpen && outerOpen.resultsAria === 'true');
  engineButton.click();
  const bothOpen = snapshot(host);
  check(spec.name + ': independent engine click synchronizes aria', bothOpen.engineClassOpen &&
    bothOpen.engineAria === 'true' && bothOpen.resultsAria === 'true');
  const spaceHandled = key(header, ' ');
  const outerClosed = snapshot(host);
  check(spec.name + ': Space closes only outer search', spaceHandled &&
    !outerClosed.resultsClassOpen && outerClosed.resultsAria === 'false' && outerClosed.engineAria === 'true');
  check(spec.name + ': input remains unchanged', JSON.stringify({start, done}) === inputBefore);

  const replay = {role: 'assistant', status: 'done', content: '', toolRounds: []};
  const replayReceipt = taskReplayIngestPage(replay, {events: [start, done],
    cursor: {next: 2, reset: false}, status: 'done', done: true}, applyQAEvent, 0);
  const duplicateReceipt = taskReplayIngestPage(replay, {events: [start, done],
    cursor: {next: 2, reset: false}}, applyQAEvent, 2);
  check(spec.name + ': real replay gate and round parity', replayReceipt.accepted === 2 &&
    duplicateReceipt.accepted === 0 && JSON.stringify(replay.toolRounds) === JSON.stringify(live.toolRounds));
  win._paperQAHistory = [replay];
  renderPaperQA();
  const paper = doc.getElementById('paperQAMessages');
  const paperInitial = snapshot(paper);
  check(spec.name + ': Paper Q&A mounts the real renderer', !!paper.querySelector('.paper-qa-tools .ptool-results-block') &&
    paperInitial.cards === initial.cards && paperInitial.rows === initial.rows &&
    paperInitial.engineUrls === initial.engineUrls);
  if (spec.name === 'empty-malformed') {
    check('empty-malformed: empty array creates no card', !host.querySelector('.vertical-domain-empty-domain'));
    check('empty-malformed: malformed values do not inject markup', !host.querySelector('script'));
  }
  if (spec.name === 'card-13-mixed') {
    const sources = host.querySelector('.vertical-card-sources')?.textContent || '';
    check('mixed: source labels merge without repeating arxiv', sources.includes('arxiv') &&
      sources.includes('hf') && sources.split('arxiv').length === 2);
    const unsafe = [...host.querySelectorAll('.vertical-row-title')].find(e => e.textContent === '<synthetic>');
    check('mixed: hostile title is text and javascript URL is not a link', !!unsafe &&
      !unsafe.querySelector('a,script') && !host.querySelector('script'));
  }
  evidence.push({name: spec.name, input: {records: recordCount, items: itemCount,
    verticalSources: spec.records.reduce((n, value) => n + value.sources.length, 0),
    engineSources: Object.keys(caseEngines).length,
    engineUrls: Object.values(caseEngines).reduce((n, urls) => n + urls.length, 0),
    bytes: Buffer.byteLength(inputBefore)}, renderMs, mountMs, htmlBytes: Buffer.byteLength(html),
    initial, outerOpen, bothOpen, outerClosed, paperInitial,
    replayAccepted: replayReceipt.accepted, duplicateAccepted: duplicateReceipt.accepted});
}
check('no network calls attempted', networkAttempts === 0);
uninstallActions();
console.log('EVIDENCE ' + JSON.stringify({engine: 'jsdom', networkAttempts, cases: evidence}));
report();
'''


@pytest.mark.unit
def test_synthetic_vertical_visibility_evidence(monkeypatch: pytest.MonkeyPatch) -> None:
    """Collect exact input/DOM evidence without ratcheting existing omissions."""
    # Avoid the shared persistent bundle cache: only test-owned scratch is used.
    monkeypatch.setenv('TOFU_TEST_BUNDLE_CACHE', 'off')
    from tests._jsdom import parse_harness_result, require_node_modules
    from tests._runtime_sections import native_module_path, runtime_section_path

    require_node_modules('jsdom', 'esbuild')
    runtime = runtime_section_path('ui/tool_rounds.js')
    qa = native_module_path('.native/fixture-paper-qa.js', ROOT / 'frontend/src/features/paper/qa.ts')
    actions = native_module_path('.native/fixture-actions.js', ROOT / 'frontend/src/action-registry.ts')
    replay = native_module_path('.native/fixture-paper-replay.js', ROOT / 'frontend/src/features/paper/push-transport.ts')
    css = ROOT / 'frontend/src/styles/application'
    result = subprocess.run(
        ['node', '-e', _JAVASCRIPT, str(ROOT), runtime, qa, actions, replay,
         str(css / '08-tool-search-results.css'), str(css / '01-message-surfaces.css')],
        cwd=ROOT, text=True, capture_output=True, env=os.environ.copy(),
    )
    assert result.returncode == 0, f'{result.stderr}\n{result.stdout}'
    passes, failures, structured = parse_harness_result(result.stdout)
    assert structured and failures == 0 and passes > 0, result.stdout
    assert 'EVIDENCE ' in result.stdout, result.stdout
    # Show the observation, including exact counts, for a reproducible `pytest -s` run.
    print(result.stdout)


@pytest.mark.visual
def test_synthetic_vertical_visibility_chromium(monkeypatch: pytest.MonkeyPatch) -> None:
    """Repeat the same data in a real browser, including actual keyboard and clipping."""
    monkeypatch.setenv('TOFU_TEST_BUNDLE_CACHE', 'off')
    from tests._jsdom import require_node_modules
    from tests._runtime_sections import native_module_path, runtime_section_path

    playwright_api = pytest.importorskip('playwright.sync_api', reason='Python Playwright is unavailable')
    require_node_modules('jsdom', 'esbuild')
    runtime = runtime_section_path('ui/tool_rounds.js')
    qa = native_module_path('.native/fixture-paper-qa.js', ROOT / 'frontend/src/features/paper/qa.ts')
    actions = native_module_path('.native/fixture-actions.js', ROOT / 'frontend/src/action-registry.ts')
    replay = native_module_path('.native/fixture-paper-replay.js', ROOT / 'frontend/src/features/paper/push-transport.ts')
    css = ROOT / 'frontend/src/styles/application'

    # Share the synthetic dataset and measurements with jsdom; adapt only the
    # clock, UTF-8 byte counter, assertions, and event harness to browser APIs.
    body = _JAVASCRIPT.split('function item(id) {', 1)[1].split(
        "check('no network calls attempted'", 1)[0]
    browser_body = r'''() => {
      const win = window, doc = document;
      const checks = [];
      const check = (name, value) => checks.push({name, value: Boolean(value)});
      const process = {hrtime: {bigint: () => BigInt(Math.floor(performance.now() * 1000000))}};
      const Buffer = {byteLength: (value) => new TextEncoder().encode(value).length};
      const uninstallActions = installActionRegistry(() => undefined);
      function item(id) {''' + body + r'''
      window.__disposeFixtureActions = uninstallActions;
      return {checks, cases: evidence};
    }'''
    attempts: list[str] = []
    with playwright_api.sync_playwright() as playwright:
        try:
            browser = playwright.chromium.launch(headless=True, args=[
                '--disable-background-networking', '--disable-component-update',
                '--disable-sync', '--no-default-browser-check',
                '--host-resolver-rules=MAP * ~NOTFOUND',
            ])
        except playwright_api.Error as error:
            pytest.skip(f'local Chromium headless shell unavailable: {error}')
        try:
            context = browser.new_context(offline=True, service_workers='block',
                                          viewport={'width': 1280, 'height': 900})
            context.route('**/*', lambda route: (attempts.append(route.request.url), route.abort()))
            page = context.new_page()
            page.set_content('<!doctype html><body><div id="chatInner"></div><div id="paperQAMessages"></div></body>')
            page.evaluate(r'''() => {
              window.__networkAttempts = 0;
              const deny = () => { window.__networkAttempts++; throw new Error('network forbidden'); };
              window.fetch = deny; window.XMLHttpRequest = deny;
              window.WebSocket = deny; window.EventSource = deny;
              window.t = (key, args) => ({
                'toolSearch.verticalLimit': 'Additional vertical results omitted from this bounded view.',
                'webSearch.results': '{n} result{s}'
              }[key] || key).replace(/\{(\w+)\}/g, (match, name) =>
                args && Object.hasOwn(args, name) ? String(args[name]) : match);
              window.Icon = () => ''; window.IconDot = () => '';
              window.escapeHtml = (s) => String(s == null ? '' : s)
                .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
              window.renderMarkdown = (s) => '<p>' + window.escapeHtml(s) + '</p>';
              window._featureFlags = {debug_mode: false}; window.projectState = {extraRoots: []};
              window._convRenderFingerprint = () => 0;
              window.conversations = []; window.activeConvId = null;
              window.getConvById = () => null; window.getActiveConv = () => null;
              window.retainedCompositionLifecycle = {add() {}, destroy() {},
                listen(target, type, listener, options) { target.addEventListener(type, listener, options); },
                interval: setInterval, timeout: setTimeout};
            }''')
            for name in ('00-design-tokens.css', '08-tool-search-results.css', '01-message-surfaces.css'):
                page.add_style_tag(content=(css / name).read_text(encoding='utf-8'))
            # Disable only timing-dependent transitions, not overflow, dimensions,
            # or other product rules; measure the post-transition geometry.
            page.add_style_tag(content='*,*::before,*::after{transition:none!important;animation:none!important}')
            for target in (runtime, qa, actions, replay):
                page.add_script_tag(content=Path(target).read_text(encoding='utf-8'))
            measured = page.evaluate(browser_body)
            failures = [row for row in measured['checks'] if not row['value']]
            assert measured['checks'] and not failures, failures
            # Last case has the outer disclosure closed and inner one open.
            # These are genuine Chromium keyboard events, not dispatchEvent.
            outer = page.locator('#chatInner .ptool-results-header')
            inner = page.locator('#chatInner .eb-toggle')
            outer.focus()
            page.keyboard.press('Enter')
            assert outer.get_attribute('aria-expanded') == 'true', page.evaluate(r'''() => ({
              active: document.activeElement?.outerHTML.slice(0, 500),
              header: document.querySelector('#chatInner .ptool-results-header')?.outerHTML.slice(0, 700),
              blocked: document.querySelector('#chatInner .ptool-results-header')?.closest('[hidden], [inert]')?.outerHTML.slice(0, 300),
            })''')
            inner.focus()
            page.keyboard.press('Enter')
            assert inner.get_attribute('aria-expanded') == 'false'
            page.keyboard.press('Space')
            assert inner.get_attribute('aria-expanded') == 'true'
            final_geometry = page.evaluate(r'''() => {
              const outer = document.querySelector('#chatInner .ptool-results-content');
              const content = document.querySelector('#chatInner .eb-content');
              const bounds = content.getBoundingClientRect();
              const rows = [...content.querySelectorAll('.eb-url-item')];
              return {inputEngineUrls: 200, domEngineUrls: rows.length,
                maxHeight: getComputedStyle(content).maxHeight,
                overflow: getComputedStyle(content).overflow,
                height: bounds.height, scrollHeight: content.scrollHeight,
                fullyInsideEngineClip: rows.filter(row => {
                  const r = row.getBoundingClientRect();
                  return r.height > 0 && r.top >= bounds.top && r.bottom <= bounds.bottom;
                }).length,
                outerAria: document.querySelector('#chatInner .ptool-results-header').getAttribute('aria-expanded'),
                engineAria: document.querySelector('#chatInner .eb-toggle').getAttribute('aria-expanded'),
                outerHeight: outer.getBoundingClientRect().height};
            }''')
            # overflow:hidden clips pointer-visible content, but a browser may
            # still scroll that box to focused descendants. Walk the native
            # keyboard order instead of assuming clipped links are unreachable.
            tab_walk = []
            for index in range(200):
                page.keyboard.press('Tab')
                if index in (0, 60, 99, 199):
                    tab_walk.append(page.evaluate(r'''() => {
                      const box = document.querySelector('#chatInner .eb-content');
                      const a = document.activeElement;
                      const br = box.getBoundingClientRect(), ar = a.getBoundingClientRect();
                      return {focused: a.textContent, scrollTop: box.scrollTop,
                        fullyInside: ar.height > 0 && ar.top >= br.top && ar.bottom <= br.bottom};
                    }'''))
            assert page.evaluate('window.__networkAttempts') == 0 and not attempts, attempts
            import json
            print('BROWSER_EVIDENCE ' + json.dumps({
                'browserVersion': browser.version, 'networkAttempts': len(attempts),
                'cases': measured['cases'], 'keyboardAndClip': final_geometry,
                'keyboardTabWalk': tab_walk,
            }, separators=(',', ':')))
            page.evaluate('window.__disposeFixtureActions()')
            context.close()
        finally:
            browser.close()


_CHAT_ENTRY = r'''
'use strict';
const fs = require('fs');
const root = process.argv[1];
let networkAttempts = 0;
const deny = () => { networkAttempts++; throw new Error('network forbidden'); };
for (const name of ['node:http', 'node:https']) {
  const mod = require(name); mod.request = deny; mod.get = deny;
}
const net = require('node:net'); net.connect = deny; net.createConnection = deny;
net.Socket.prototype.connect = deny;
const dns = require('node:dns'); dns.lookup = deny; dns.resolve = deny;
const dgram = require('node:dgram'); dgram.createSocket = deny;
global.fetch = deny;
const {setup} = require(root + '/tests/_jsdom_harness.js');
const dom = setup({root, html:'<!doctype html><body><main id="chat"></main></body>',
  targets:[process.argv[2], process.argv[3]], globals:{_featureFlags:{debug_mode:false},
    projectState:{extraRoots:[]}, conversations:[], activeConvId:null}});
const win = dom.window, doc = dom.document;
win.fetch = global.fetch = deny; win.WebSocket = win.XMLHttpRequest = deny;
let renderDeps = null;
global.createClassicConversationRenderers = deps => {renderDeps = deps; return {};};
global.conversationSyncApi = {};
global.requiredApiTransport = {pageRequestId: () => 'fixture'};
global.createBranchComposerSession = () => ({current(){return null;},close(){}});
global.humanGuidancePresentation = {
  read(){return null;},patch(){return null;},decorate(_c, round){return round;},clearConversation(){}
};
global.createPlanDecisionBar = () => ({render(){},activateConversation(){}});
global.createConversationSurfaceController = () => ({});
global.createTransientTurnOverlay = () => ({});
global.activeConversationAttemptIds = () => [];
global.activeMainConversationAttemptId = () => null;
global.orderedConversationTurns = () => [];
global.latestConversationTurn = () => null;
global.conversationHasActor = () => false;
global.createPaperPreviewChanges = () => ({});
global.createAutomationManagementClient = () => ({});
global.createConversationTurnRuntime = () => ({
  emptyState(){return {};},reducer(s){return s;},readRuntimeState(){return null;}
});
global.renderContextProvenanceHtml = () => '';
global.contextProvenanceFacts = () => [];
global._registeredFallbackRoute = () => null;
const inert = new Proxy(function(){}, {
  get: (_target,key) => key === 'then' ? undefined :
    key === Symbol.toPrimitive ? () => '' : inert,
  apply: () => inert,
});
for (const [name] of fs.readFileSync(process.argv[5], 'utf8').matchAll(/\bcreate[A-Z][A-Za-z0-9_]*\b/g)) {
  if (!(name in global)) global[name] = () => inert;
}
(0,eval)(fs.readFileSync(process.argv[4], 'utf8'));
if (!renderDeps || typeof _renderToolSlot !== 'function') throw Error('real chat adapter/slot missing');
const dispose = installActionRegistry(() => undefined);
let serial = 0;
const verticals = [13, ...Array(52).fill(8), ...Array(12).fill(7)].map((n,i) => ({
  domain:'domain-'+i, sources:[{source:'source-'+i,identifier:'query-'+i}],
  items:Array.from({length:n},()=>({title:'item-'+serial,url:'https://fixture.invalid/'+serial++}))
}));
const round = {roundNum:1,toolName:'web_search',toolCallId:'fixture',status:'done',
  query:'synthetic',results:[],verticals};
function turn(status, value) {return {turnId:'turn-fixture',status,
  source:{conversationId:'conv-fixture',projection:{toolRounds:[value]}}};}
const host = doc.getElementById('chat');
function mount(status, value) {
  host.innerHTML = renderDeps.renderToolBlockHtml({round:value},turn(status,value));
  const header = host.querySelector('.ptool-results-header');
  return {header, cards:host.querySelectorAll('.vertical-card').length,
    rows:host.querySelectorAll('.vertical-row').length,
    notices:host.querySelectorAll('.vertical-result-limit').length};
}
const live = mount('running',round);
if (!live.header) throw Error('chat tool row missing');
const beforeAria = live.header.getAttribute('aria-expanded');
const key = new win.KeyboardEvent('keydown',{key:'Enter',bubbles:true,cancelable:true});
live.header.dispatchEvent(key);
const afterAria = live.header.getAttribute('aria-expanded');
const restored = JSON.parse(JSON.stringify(round));
const replay = mount('completed',restored);
if (!replay.header || !key.defaultPrevented || beforeAria !== 'false' || afterAria !== 'true')
  throw Error('chat disclosure did not use the real action/keyboard route');
if (live.cards !== replay.cards || live.rows !== replay.rows || live.notices !== replay.notices)
  throw Error('chat live/restored projections disagree');
if (networkAttempts) throw Error('unexpected network');
console.log('CHAT_ENTRY_EVIDENCE '+JSON.stringify({
  input:{records:verticals.length,items:verticals.reduce((n,v)=>n+v.items.length,0)},
  live:{cards:live.cards,rows:live.rows,notices:live.notices,beforeAria,afterAria},
  restored:{cards:replay.cards,rows:replay.rows,notices:replay.notices,
    aria:replay.header.getAttribute('aria-expanded')},networkAttempts}));
dispose();
'''


@pytest.mark.unit
def test_synthetic_chat_turn_renderer_entry(monkeypatch: pytest.MonkeyPatch) -> None:
    """Use the real chat Turn renderer port and slot on live/restored rounds."""
    monkeypatch.setenv('TOFU_TEST_BUNDLE_CACHE', 'off')
    from tests._jsdom import require_node_modules
    from tests._runtime_sections import native_module_path, runtime_section_path

    require_node_modules('jsdom', 'esbuild')
    runtime = runtime_section_path('ui/tool_rounds.js')
    actions = native_module_path('.native/fixture-chat-actions.js', ROOT / 'frontend/src/action-registry.ts')
    turn_store = runtime_section_path('main/conversation_turn_store.js')
    prelude = ROOT / 'frontend/src/runtime/sections/_prelude.js'
    result = subprocess.run(['node', '-e', _CHAT_ENTRY, str(ROOT), runtime, actions,
                             turn_store, str(prelude)], cwd=ROOT, text=True,
                            capture_output=True, env=os.environ.copy())
    assert result.returncode == 0, f'{result.stderr}\n{result.stdout}'
    assert 'CHAT_ENTRY_EVIDENCE ' in result.stdout
    print(result.stdout)
