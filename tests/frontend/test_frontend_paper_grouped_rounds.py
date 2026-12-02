"""Paper event projections through the shared grouped tool renderer, offline.

The 101 *rounds* here are distinct from 101 search results in a single round.
All inputs are synthetic and no API, model, or remote page is contacted.
"""
from __future__ import annotations

import os

import pytest

from tests._jsdom import JS_DIR, run_harness
from tests._paper_vite import compiled_typescript
from tests._runtime_sections import runtime_section_path

pytestmark = pytest.mark.unit
ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..', '..'))
PAPER_QA = os.path.join(ROOT, 'frontend', 'src', 'features', 'paper', 'qa.ts')

_ENTRY = r"""
import * as qa from './qa';
import * as rec from './recommend';
import * as report from './report-events';
import * as reportRuntime from './report-runtime';
import { paperIngestEvent } from './push-transport';
import { featureRegistry } from '../../feature-registry';
(globalThis as any).paperOwners = { qa, rec, report, reportRuntime, paperIngestEvent, featureRegistry };
"""

_BODY = r"""
const { setup } = require(process.env.JSDOM_HARNESS);
const { window, document, check, report } = setup({
  root: process.argv[3],
  html: '<!DOCTYPE html><body><textarea id="paperQAInput">Synthetic question</textarea><div id="paperQAMessages"></div>' +
    '<div id="paperPdfViewer"></div><div id="reportContent"><div id="reportToolZone"></div></div></body>',
  targets: [process.argv[4], process.argv[2], process.argv[5], process.argv[6], process.argv[7]],
  globals: { _convRenderFingerprint: () => 0, conversations: [], activeConvId: null,
    getToolRoundsFromMsg: (message) => message.toolRounds || [] },
});
window.renderToolRoundsHTML = global.renderToolRoundsHTML;
global._syncReportToolbar = () => {};
const { qa, rec, report: reports, reportRuntime, paperIngestEvent, featureRegistry } = global.paperOwners;
// Neither the fixtures nor the real handlers may leave this process.
global.fetch = window.fetch = () => { throw new Error('network forbidden'); };
window.XMLHttpRequest = class { constructor() { throw new Error('network forbidden'); } };
const result = n => ({ title:`Synthetic result ${n}`, source:'fixture',
  url:`https://example.invalid/${n}`, snippet:`Synthetic excerpt ${n}` });
const events = [];
for (let n=1; n<=101; n++) {
  events.push({seq:events.length, type:'tool_start', roundNum:n, llmRound:n-1,
    toolName:'web_search', toolCallId:`call-${n}`, attentionKind:'routine', query:`Synthetic query ${n}`});
  events.push({seq:events.length, type:'tool_done', roundNum:n, results:[result(n)]});
}
const expected = Array.from({length:101}, (_,i)=>String(i+1));
const originalEvents = JSON.stringify(events);
function exactIdentities(rounds) {
  return rounds.length === 101 && rounds.every((row,i) => row.roundNum === i+1
    && row.toolCallId === `call-${i+1}` && row.query === `Synthetic query ${i+1}`);
}
function ingest(state, apply) {
  for (const event of events) paperIngestEvent(state, event, apply);
  // Push/poll overlap must not duplicate or replace a projected round.
  check('duplicate_seq_rejected', paperIngestEvent(state, events.at(-1), apply) === false);
}
function assertPanel(name, container) {
  const panel = container.querySelector('.ptool-panel');
  check(name + '_panel_exists', !!panel);
  if (!panel) return;
  const slots = [...panel.querySelectorAll('[data-prn]')];
  const header = panel.querySelector('.ptool-panel-header');
  const marker = panel.querySelector('.ptool-truncated');
  console.log(`COUNTS ${name} initial=${slots.length} first=${slots[0]?.dataset.prn} last=${slots.at(-1)?.dataset.prn} marker=${marker?.dataset.hiddenCount || 'none'}`);
  check(name + '_header_count', panel.querySelector('.ptool-panel-body')?.dataset.fullCount === '101');
  check(name + '_default_collapsed', panel.classList.contains('collapsed') && header?.getAttribute('aria-expanded') === 'false');
  header?.focus(); header?.click();
  check(name + '_disclosure_click_and_focus', document.activeElement === header && !panel.classList.contains('collapsed') && header.getAttribute('aria-expanded') === 'true');
  if (marker) marker.click();
  const expanded = [...panel.querySelectorAll('[data-prn]')].map(node=>node.dataset.prn);
  console.log(`COUNTS ${name} expanded=${expanded.length} first=${expanded[0]} last=${expanded.at(-1)} marker=${!!panel.querySelector('.ptool-truncated')}`);
  check(name + '_complete_order', JSON.stringify(expanded) === JSON.stringify(expected));
  check(name + '_no_false_hidden_notice', !panel.querySelector('.ptool-truncated'));
  check(name + '_unique_titles', [...panel.querySelectorAll('[data-prn]')].every((node,i)=>
    node.querySelector('.search-result-title')?.textContent.startsWith(`Synthetic result ${i+1}`)));
  header?.click();
  check(name + '_recollapse', panel.classList.contains('collapsed') && header.getAttribute('aria-expanded') === 'false');
}

(async () => {
const assistant = {role:'assistant', content:'', status:'done', toolRounds:[]};
ingest(assistant, qa.applyQAEvent);
check('qa_projection_exact_ids', exactIdentities(assistant.toolRounds));
featureRegistry._paperQAHistory = [assistant];
qa.renderPaperQA();
assertPanel('qa', document.getElementById('paperQAMessages'));

const stream = rec.newRecStream('offline fixture');
ingest(stream, rec.applyRecommendEvent); stream.status='done';
check('rec_projection_exact_ids', exactIdentities(stream.toolRounds));
featureRegistry._recStream = stream;
rec.paintRecommendNow();
const research = document.querySelector('[data-rec-research]');
check('rec_research_collapsed', !!research && !research.open && !research.hidden);
research.open = true;
assertPanel('recommend', research);
const recHeader = research.querySelector('.ptool-panel-header');
recHeader.focus(); recHeader.click();
const newStart = {seq:events.length, type:'tool_start', roundNum:102,
  toolName:'web_search', toolCallId:'call-102', attentionKind:'routine', query:'Synthetic query 102'};
const newDone = {seq:events.length+1, type:'tool_done', roundNum:102, results:[result(102)]};
// The fixture only marks the stream done to paint its settled panel; keep it
// live while injecting the new round so this stays an ordering assertion, not
// a claim that terminal streams accept late activity.
stream.status='running';
paperIngestEvent(stream, newStart, rec.applyRecommendEvent);
paperIngestEvent(stream, newDone, rec.applyRecommendEvent);
stream.status='done';
rec.paintRecommendNow();
check('rec_new_event_keeps_order_and_reader_state', research.querySelectorAll('[data-prn]').length === 102
  && research.querySelector('[data-prn="102"]').textContent.includes('Synthetic result 102')
  && research.querySelector('.ptool-panel-header') === recHeader
  && document.activeElement === recHeader && recHeader.getAttribute('aria-expanded') === 'true');

const state = reports.makeReportStreamState('paper-fixture','en','task-fixture','report');
const viewPort = {cache:'',meta:null,langKey:()=> 'report:en'};
const applyReport = reports.createReportEventProjection({ isActivePaper:()=>true,
  viewFor:()=>viewPort, setPaperHash:()=>{}, rememberSnapshot:()=>{},
  persistReviewVenue:()=>{}, applyResolvedTitle:()=>{} });
ingest(state, applyReport); state.status='done';
check('report_projection_exact_ids', exactIdentities(state.toolRounds) && state.segments.length === 101);
const view = {kind:'report', containerId:'reportContent', idPrefix:'report', stream:state};
_paintReportFromState(view);
assertPanel('report_timeline', document.getElementById('reportToolZone'));
// An older snapshot may legitimately retain toolRounds without segment data.
// Exercise the real report presenter's grouped fallback, not a fabricated panel.
const fallback = {...state, segments:[], _lastToolKey:''};
view.stream = fallback;
_paintReportFromState(view);
assertPanel('report_fallback', document.getElementById('reportToolZone'));

const many = [{roundNum:1, toolName:'web_search', toolCallId:'one-call', status:'done',
  query:'one synthetic query', results:Array.from({length:101},(_,i)=>result(i+1))}];
const control = document.createElement('div');
control.innerHTML = renderToolRoundsHTML(many, false);
console.log(`COUNTS single_round=${control.querySelectorAll('[data-prn]').length} search_items=${control.querySelectorAll('.search-result-item').length} input_items=${many[0].results.length}`);
check('single_round_control_is_one_round', control.querySelectorAll('[data-prn]').length === 1 && many[0].results.length === 101);

// Untrusted result content remains text and unsafe URLs cannot become links.
const malicious = [{roundNum:1, toolName:'web_search', toolCallId:'evil', status:'done',
  query:'unsafe <svg onload=alert(1)>', results:[{title:'<img src=x onerror=alert(1)>', url:'javascript:alert(1)', source:'<svg>'}]}];
control.innerHTML = renderToolRoundsHTML(malicious, false);
check('untrusted_title_is_text', !control.querySelector('img,svg[onload]') && control.textContent.includes('<img src=x onerror=alert(1)>'));
check('unsafe_link_not_active', !control.querySelector('a[href^="javascript:"]'));

// Exercise each actual start/poll handler with an overlapping push/poll page.
// Only transport responses are substituted; the feature reducers and painters
// and the shared renderer above are the production owners.
const subscriptions = new Map();
featureRegistry.pushSubscribe = (_channel, taskId, handler) => subscriptions.set(taskId, handler);
featureRegistry.pushUnsubscribe = (_channel, taskId) => subscriptions.delete(taskId);
const page = taskId => ({ok:true, status:200, json:async()=>{
  subscriptions.get(taskId)?.(events[0]);
  return {ok:true, status:taskId === 'report-task' ? 'running' : 'done', events,
    next_cursor:events.length, cursor:{requested:0,next:events.length,reset:false}, results:[]};
}});
featureRegistry.Api = {paper:{
  qaStart:async()=>({ok:true,task_id:'qa-task'}), qaPoll:async()=>page('qa-task'),
  recommendStart:async()=>({ok:true,task_id:'rec-task'}), recommendPoll:async()=>page('rec-task'),
  reportStart:async()=>({ok:true,task_id:'report-task'}), reportPoll:async()=>page('report-task'),
}};
featureRegistry._paperQAHistory = [];
featureRegistry._paperQAStreaming = false;
featureRegistry._paperQAAbortRequested = false;
featureRegistry._activePaperId = 'paper-fixture';
featureRegistry._paperParsedText = 'synthetic source';
window._paperHash = 'a'.repeat(32);
await qa.sendPaperQuestion();
check('qa_actual_start_and_poll', exactIdentities(featureRegistry._paperQAHistory.at(-1).toolRounds) && !subscriptions.has('qa-task'));
assertPanel('qa_start', document.getElementById('paperQAMessages'));
// A fresh view starts from defaults; the earlier view intentionally retained
// its own reader choice during reconciliation.
document.getElementById('paperPdfViewer').replaceChildren();
await rec.recommendPapers('synthetic description');
rec.paintRecommendNow();
check('recommend_actual_start_and_poll', exactIdentities(featureRegistry._recStream.toolRounds) && !subscriptions.has('rec-task'));
const startedResearch = document.querySelector('[data-rec-research]'); startedResearch.open=true;
assertPanel('recommend_start', startedResearch);

let reportPainted;
const reportPaint = new Promise(resolve=>{ reportPainted=resolve; });
featureRegistry._applyReportEventRaw = applyReport;
featureRegistry._renderReportSkeleton = container => { container.innerHTML='<div id="reportToolZone"></div>'; };
featureRegistry._syncReportToolbar = () => {};
featureRegistry._paintReportFromState = current => {
  _paintReportFromState(current);
  if (current.stream?.toolRounds.length === 101) reportPainted();
};
const startedView = {kind:'report',containerId:'reportContent',idPrefix:'report',
  langKey:()=> 'en', uiLang:()=> 'en', model:'fixture', cache:'', stream:null};
await reportRuntime.generatePaperReport(false, startedView);
await reportPaint;
check('report_actual_start_and_poll', exactIdentities(startedView.stream.toolRounds) && startedView.stream.segments.length === 101);
assertPanel('report_start', document.getElementById('reportToolZone'));
reportRuntime.resetReportLocalState(startedView);
check('report_subscription_released', !subscriptions.has('report-task'));
check('events_unchanged', JSON.stringify(events) === originalEvents);
report();
})().catch(error => { console.error(error); process.exitCode=1; });
"""


def test_paper_event_rounds_are_complete_in_shared_renderer():
    with compiled_typescript(PAPER_QA, contents=_ENTRY) as paper:
        output = run_harness(
            target_js=os.path.join(JS_DIR, 'ui', 'tool_rounds.js'), body_js=_BODY,
            extra_targets=[os.path.join(JS_DIR, 'ui', 'streaming_swarm_panel.js'),
                           os.path.join(JS_DIR, 'upload_preview.js'),
                           runtime_section_path('paper/report.js', scope_prelude=False), paper],
            min_pass=30, timeout=240, label='paper grouped tool rounds',
        )
        print('\n'.join(line for line in output.splitlines() if line.startswith('COUNTS ')))
