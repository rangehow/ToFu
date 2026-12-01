"""Paper batch progress reaches the real report/recommend projection and DOM.

Synthetic task frames traverse the actual typed Paper owners, the retained
push subscription, the shared sequence gate and the retained tool renderer.
No network or service process participates.
"""
from __future__ import annotations

import os
import subprocess

import pytest

from tests._jsdom import JS_DIR, parse_harness_result, require_node_modules
from tests._paper_vite import compiled_typescript
from tests._runtime_sections import runtime_section_path

pytestmark = pytest.mark.unit
ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), '..', '..'))
PAPER = os.path.join(ROOT, 'frontend', 'src', 'features', 'paper', 'qa.ts')

_ENTRY = r"""
import * as rec from './recommend';
import * as report from './report-events';
import * as runtime from './report-runtime';
import { featureRegistry } from '../../feature-registry';
(globalThis as any).batchOwners = { rec, report, runtime, featureRegistry };
"""

_BODY = r"""
const { setup } = require(process.env.JSDOM_HARNESS);
const { window, document, check, report } = setup({
  root: process.argv[3],
  html:'<!DOCTYPE html><body><div id="paperPdfViewer"></div>' +
    '<div id="reportContent"><div id="reportToolZone"></div><div id="reportBodyContent"></div></div>' +
    '<button id="reportStop"><span>Stop</span></button></body>',
  targets:[process.argv[4], process.argv[2], process.argv[5], process.argv[6], process.argv[7]],
  globals:{_convRenderFingerprint:()=>0, conversations:[], activeConvId:null,
    t:(key,params)=>key==='ptc.calls.unsuccessful'
      ? `${params.n} did not complete successfully` : key,
    getToolRoundsFromMsg:message=>message.toolRounds || [], _captureReadingAnchor:()=>{}},
});
global.fetch = window.fetch = () => { throw Error('network forbidden'); };
window.XMLHttpRequest = class { constructor() { throw Error('network forbidden'); } };
window.renderToolRoundsHTML = global.renderToolRoundsHTML;
global._syncReportToolbar = () => {};
const {rec,report:events,runtime,featureRegistry:g} = global.batchOwners;
const subscriptions = new Map();
g.pushSubscribe = (_channel,id,handler) => subscriptions.set(id,handler);
g.pushUnsubscribe = (_channel,id,handler) => {
  if (subscriptions.get(id) === handler) subscriptions.delete(id);
};
g.Api = {paper:{reportAbort:async()=>({ok:true}), recommendAbort:async()=>({ok:true}),
  reportPoll:()=>new Promise(()=>{}), recommendPoll:()=>new Promise(()=>{})}};
g._activePaperId = 'fixture-paper';
function mountReport(taskId) {
  const view = {kind:'report',containerId:'reportContent',idPrefix:'report',
    stopBtnId:'reportStop',langKey:()=> 'en',cache:'',meta:null,
    stream:events.makeReportStreamState('fixture-paper','en',taskId)};
  g._applyReportEventRaw = events.createReportEventProjection({
    isActivePaper:id=>id===g._activePaperId, viewFor:()=>view,
    setPaperHash:()=>{}, rememberSnapshot:()=>{}, persistReviewVenue:()=>{},
    applyResolvedTitle:()=>{}});
  g._paintReportFromState = current => _paintReportFromState(current);
  runtime.attachReportPush(view,view.stream);
  return view;
}
const start=(seq,roundNum,toolCallId)=>({seq,type:'tool_start',roundNum,llmRound:roundNum-1,
  toolName:'web_search',toolCallId,query:'Synthetic search'});
const progress=(seq,roundNum,toolCallId,batchDone,batchTotal,batchOk)=>({seq,type:'tool_progress',
  roundNum,toolCallId,toolName:'web_search',batchDone,batchTotal,batchOk,
  batchItem:'SYNTH_SECRET_ITEM',detail:'SYNTH_SECRET_DETAIL'});
const row=(root,n)=>root.querySelector('[data-prn="'+n+'"]');
const reportRoot=document.getElementById('reportContent');

// ── normal completion: first item arrives while the batch runs ──
const view = mountReport('report-task');
const pushReport = subscriptions.get('report-task');
pushReport(start(0,1,'SYNTH_PRIVATE_CALL_A'));
check('report_start_has_real_tool_row',!!row(reportRoot,1));
pushReport(progress(1,1,'SYNTH_PRIVATE_CALL_A',1,3,true));
check('report_first_item_in_real_dom',row(reportRoot,1)?.textContent.includes('1/3'));
check('report_progress_has_live_status',row(reportRoot,1)?.querySelector('[role="status"][aria-live="polite"]') != null);
check('report_progress_does_not_copy_item_detail',!row(reportRoot,1)?.textContent.includes('SYNTH_SECRET'));

// ── mid-batch failure still counts and the batch keeps running ──
pushReport(progress(2,1,'SYNTH_PRIVATE_CALL_A',2,3,false));
check('report_mid_failure_visible',row(reportRoot,1)?.textContent.includes('2/3')
  && row(reportRoot,1)?.textContent.includes('≥1 did not complete successfully'));

// ── a second failure is counted once; out-of-order replay cannot rewind ──
pushReport(progress(3,1,'SYNTH_PRIVATE_CALL_A',3,3,false));
pushReport(progress(4,1,'SYNTH_PRIVATE_CALL_A',1,3,true));
check('report_out_of_order_no_regression',row(reportRoot,1)?.textContent.includes('3/3'));
check('report_distinct_failures',row(reportRoot,1)?.textContent.includes('≥2 did not complete successfully'));

// ── whole batch ends: the tool row settles, no spinner and no later item ──
pushReport({seq:5,type:'tool_done',roundNum:1,toolCallId:'SYNTH_PRIVATE_CALL_A',
  results:[{title:'Synthetic final tool result',url:'https://example.invalid/paper'}]});
check('report_batch_terminal_row',view.stream.toolRounds[0].status==='done'
  && !row(reportRoot,1)?.querySelector('.ptool-batch-progress'));
pushReport(progress(6,1,'SYNTH_PRIVATE_CALL_A',3,3,false));
check('report_tool_terminal_fences_late_item',view.stream.toolRounds[0]._batchFailed===2
  && view.stream.toolRounds[0]._batchDone===3);
pushReport({seq:7,type:'delta',delta:'Synthetic live report',llmRound:2});
check('report_text_still_renders',reportRoot.textContent.includes('Synthetic live report'));

// ── reconnect: a fresh view replays a mid-batch window and shows CURRENT n/N ──
runtime.stopPaperReport(view);
const resumed = mountReport('report-task-resumed');
const pushResumed = subscriptions.get('report-task-resumed');
pushResumed(start(8,1,'SYNTH_PRIVATE_CALL_B'));
pushResumed(progress(9,1,'SYNTH_PRIVATE_CALL_B',4,7,true));
check('reconnect_shows_current_ordinal',row(reportRoot,1)?.textContent.includes('4/7')
  && resumed.stream.toolRounds[0]._batchDone===4);
pushResumed({seq:10,type:'done',report:'Synthetic final body'});
const stale = resumed.stream.toolRounds[0]._batchDone;
pushResumed(progress(11,1,'SYNTH_PRIVATE_CALL_B',7,7,true));
check('terminal_report_fences_late_item',resumed.stream.toolRounds[0]._batchDone===stale);

// ── recommendation uses its own real subscription and painter ──
const recStream=rec.newRecStream('synthetic request'); recStream.taskId='rec-task';
recStream.status='running'; g._recStream=recStream;
void rec.pollRecommendTask(recStream);
const pushRec=subscriptions.get('rec-task');
pushRec(start(0,1,'SYNTH_PRIVATE_REC'));
rec.paintRecommendNow();
pushRec(progress(1,1,'SYNTH_PRIVATE_REC',1,2,true));
rec.paintRecommendNow();
const viewer=document.getElementById('paperPdfViewer');
check('recommend_progress_in_actual_dom',viewer.textContent.includes('1/2'));
check('recommend_progress_does_not_copy_item_detail',!viewer.textContent.includes('SYNTH_SECRET'));
pushRec(progress(2,1,'SYNTH_PRIVATE_REC',2,2,false));
rec.paintRecommendNow();
check('recommend_failure_visible',viewer.textContent.includes('≥1 did not complete successfully'));
pushRec({seq:3,type:'tool_done',roundNum:1,toolCallId:'SYNTH_PRIVATE_REC',status:'done'});
rec.paintRecommendNow();
check('recommend_batch_terminal_row',recStream.toolRounds[0].status==='done');
report();
"""


def test_paper_batch_progress_uses_real_push_projection_and_tool_dom():
    require_node_modules('jsdom', 'vite')
    with compiled_typescript(PAPER, contents=_ENTRY) as bundle:
        process = subprocess.run(
            ['node', '-e', '(function(){\n' + _BODY + '\n})();', 'paper-batch-fixture',
             os.path.join(JS_DIR, 'ui', 'tool_rounds.js'), ROOT,
             os.path.join(JS_DIR, 'ui', 'streaming_swarm_panel.js'),
             os.path.join(JS_DIR, 'upload_preview.js'),
             runtime_section_path('paper/report.js', scope_prelude=False), bundle],
            capture_output=True, text=True, timeout=240,
            env={**os.environ, 'JSDOM_HARNESS': os.path.join(ROOT, 'tests', '_jsdom_harness.js')},
        )
    assert process.returncode == 0, process.stderr + process.stdout
    passed, failed, structured = parse_harness_result(process.stdout)
    assert structured and failed == 0, process.stdout
    assert passed == 16, process.stdout
