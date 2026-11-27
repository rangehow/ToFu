"""Synthetic jsdom regression for Paper repaint member identity (no browser/network)."""
from __future__ import annotations

import os
from pathlib import Path

import pytest

from tests._jsdom import run_harness
from tests._paper_vite import compiled_typescript

pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]
QA = ROOT / 'frontend/src/features/paper/qa.ts'
REPORT = ROOT / 'frontend/src/runtime/sections/paper/report.js'

_ENTRY = r"""
import * as qa from './qa';
import * as events from './report-events';
import * as runtime from './report-runtime';
import * as groups from '../../conversation/ui/tool-groups/index';
import * as timeline from '../../conversation/ui/segment-timeline/index';
import * as grouping from '../../conversation/presentation/tool-execution-groups';
import { featureRegistry } from '../../feature-registry';
import { escapeHtml } from '../../html-safety';
import { reconcileRichCardHtml } from '../../conversation/ui/rich-card-reconciliation';
(globalThis as any).paperIdentityOwners = { qa, events, runtime, groups, timeline, grouping,
  featureRegistry, escapeHtml, reconcileRichCardHtml };
"""

_BODY = r"""
const fs = require('fs');
const { setup } = require(process.env.JSDOM_HARNESS);
const { window, document, check, report } = setup({root:process.argv[3],
  html:'<!doctype html><body><main id="fixture"></main><button id="outside">outside</button></body>',
  targets:[process.argv[2]]});
global.fetch = window.fetch = () => { throw new Error('network forbidden'); };
window.XMLHttpRequest = class { constructor() { throw new Error('network forbidden'); } };
const {qa,events,runtime,groups,timeline,grouping,featureRegistry,escapeHtml,reconcileRichCardHtml} = global.paperIdentityOwners;
const mode = process.argv[5];
const reportSource = fs.readFileSync(process.argv[4], 'utf8');
const ports = {text:(key,values={})=>key+' '+(values.n ?? ''), icon:()=>'',
  markdown:value=>'<p>'+escapeHtml(value)+'</p>', cleanTranslation:value=>value,
  renderLine:r=>'<div class="ptool-line"><details><summary>'+escapeHtml(r.query)+'</summary>'
    +'<button type="button" class="fixture-action">'+escapeHtml(r.toolCallId)+'</button>'
    +(r.nestedPoll?'<span data-prn="poll-nested">Synthetic poll</span>':'')+'</details></div>',
  renderSwarm:()=>null, renderProgram:()=>'', debugEnabled:()=>false, taskIdForRound:()=>'', debugLog:()=>{}};
const ui = groups.createToolGroupPresentation(ports);
const renderTools = rows => {
  const html=ui.renderPanel(rows);
  if(!rows.some(item=>item.externalKey || item.externalGroupKey)) return html;
  // Exercise the reconciler's pre-existing presenter-key fence on a direct slot.
  const template=document.createElement('template'); template.innerHTML=html;
  for(const item of rows) if(item.externalKey || item.externalGroupKey) {
    const slot=template.content.querySelector('.ptool-turn > [data-prn="'+item.roundNum+'"]');
    if(slot && item.externalKey) slot.dataset.richKey=item.externalKey;
    if(slot && item.externalGroupKey) slot.parentElement.dataset.richKey=item.externalGroupKey;
  }
  return template.innerHTML;
};
const renderTimeline = (segments,message) => timeline.renderToolSegmentTimeline(segments,message.toolRounds, {
  groupSegments:grouping.computeExecutionBatches, isSuperseded:()=>false, createSession:ui.createSession,
  renderBatch:(_segments,group,_all,renderGroups)=>renderGroups(group),
  panel:(group,all,active)=>grouping.presentToolExecutionPanel(group,all,active,ports.text,escapeHtml,ports.icon()),
});
featureRegistry.renderToolRoundsHTML = renderTools;
featureRegistry.t = key=>key;
featureRegistry._activePaperId = 'synthetic-paper';
function row(n, llmRound=7) { return {roundNum:n, llmRound, toolName:'read_files',
  toolCallId:'call-'+n, query:'Synthetic '+n, status:'done', attentionKind:'routine'}; }
function fixture(rows) {
  const main=document.getElementById('fixture');
  if (mode==='qa') {
    main.innerHTML='<div id="paperQAMessages"></div>';
    const owner={role:'assistant',content:'Synthetic answer',status:'done',toolRounds:rows};
    featureRegistry._paperQAHistory=[owner];
    qa.renderPaperQA();
    return {owner, paint:()=>qa.renderPaperQA(), root:document.getElementById('paperQAMessages')};
  }
  main.innerHTML='<div id="paperReportContent"></div>';
  const runtimeScope={_activePaperId:'synthetic-paper',_captureReadingAnchor:()=>null,
    _loadReadingPosition:()=>null,_restoreReadingAnchor:()=>{}};
  const isTimeline=mode.includes('timeline');
  const isFinal=mode.includes('final');
  const presenter=new Function('runtimeScope','createReportEventProjection','releaseReportArticle',
    'escapeHtml','renderToolRoundsHTML','renderSegmentTimelineHTML','reportSegmentsForRender',
    'renderMarkdown','enhanceReportArticle','syncReportFinishTag','buildReportTableOfContents',
    'mountReportArticle','t','reconcileRichCardHtml',reportSource+'\nreturn {paint:_paintReportFromState};')(
    runtimeScope,()=>()=>{},()=>{},escapeHtml,renderTools,isTimeline?renderTimeline:()=>'',events.reportSegmentsForRender,
    mode.includes('missing')?null:(text=>'<p><a href="#fixture">'+escapeHtml(text)+'</a></p>'),
    ()=>[],()=>{},()=>'',()=>{},key=>key,reconcileRichCardHtml);
  const owner={paperId:'synthetic-paper',status:isFinal?'done':'running',lang:'en',toolRounds:rows,
    segments:isTimeline?rows.map(item=>({type:'tool_use',id:item.toolCallId,llmRound:item.llmRound})):[],
    thinkingText:'',fullText:isFinal?'Synthetic final report':'',contentStarted:isFinal};
  const view={kind:'report',containerId:'paperReportContent',idPrefix:'report',stream:owner};
  const paint=()=>presenter.paint(view);
  paint();
  return {owner,view,paint,root:document.getElementById('paperReportContent')};
}
function slot(root,n) { return root.querySelector('[data-prn="'+n+'"]'); }
function openAndFocus(root,n) {
  const panel=root.querySelector('.ptool-panel');
  panel.classList.remove('collapsed');
  panel.querySelector(':scope > .ptool-panel-header')?.setAttribute('aria-expanded','true');
  const group=slot(root,n).closest('.ptool-turn');
  group.classList.remove('collapsed');
  group.querySelector(':scope > .ptool-turn-head')?.setAttribute('aria-expanded','true');
  const details=slot(root,n).querySelector('details');
  details.open=true;
  const summary=details.querySelector('summary');
  summary.focus();
  return {panel,group,slot:slot(root,n),details,summary};
}
function replaceRound(owner,n) {
  const index=owner.toolRounds.findIndex(item=>item.roundNum===n);
  const previous=owner.toolRounds[index];
  owner.toolRounds[index]={...previous,toolCallId:'replacement-'+n,query:'Replacement '+n};
  if(owner.segments) for(const segment of owner.segments) {
    if(segment.type==='tool_use' && segment.id===previous.toolCallId) segment.id='replacement-'+n;
  }
}

// A surviving peer keeps the group alive, but cannot authorize reuse of a
// replacement occurrence at the same data-prn.
{
  const f=fixture([row(1),row(2)]);
  const survivor=openAndFocus(f.root,1);
  const replaced=openAndFocus(f.root,2);
  f.root.querySelector('[data-prn="1"] summary').focus();
  replaceRound(f.owner,2); f.paint();
  const after=slot(f.root,2);
  console.log('SAME-BATCH '+mode+' '+JSON.stringify({survivor:slot(f.root,1)===survivor.slot,
    replaced:after===replaced.slot,replacedOpen:after.querySelector('details').open,
    survivorFocus:document.activeElement===survivor.summary}));
  check(mode+'_expected_timeline',!!f.root.querySelector('.seg-timeline')===mode.includes('timeline'));
  check(mode+'_group_survives',f.root.querySelector('.ptool-turn')===survivor.group);
  check(mode+'_survivor_node_open',slot(f.root,1)===survivor.slot && survivor.details.open);
  check(mode+'_survivor_focus',document.activeElement===survivor.summary);
  check(mode+'_replacement_node_new',after!==replaced.slot && after.querySelector('details')!==replaced.details);
  check(mode+'_replacement_default_closed',!after.querySelector('details').open);
  check(mode+'_replacement_content',after.textContent.includes('Replacement 2') && after.textContent.includes('replacement-2'));
}
// If the replaced node held focus, it cannot lend focus to the new object.
{
  const f=fixture([row(1),row(2)]);
  const replaced=openAndFocus(f.root,2);
  replaceRound(f.owner,2); f.paint();
  check(mode+'_removed_focused_node',!replaced.summary.isConnected);
  check(mode+'_safe_focus_fallback',document.activeElement===f.root);
  check(mode+'_replacement_not_focused',!slot(f.root,2).contains(document.activeElement));
}
report();
"""


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-timeline', 'report-final', 'report-final-timeline'])
def test_repaint_preserves_only_the_same_round_occurrence(mode):
    with compiled_typescript(QA, contents=_ENTRY) as bundle:
        output = run_harness(bundle, _BODY, extra_targets=[os.fspath(REPORT), mode],
                             expect_pass=10, label='paper member repaint '+mode)
        print('\n'.join(line for line in output.splitlines() if line.startswith('SAME-BATCH ')))


_SETUP = _BODY.split('// A surviving peer keeps the group alive,')[0]

_FALLBACK = _SETUP + r"""
const rows=Array.from({length:101},(_,i)=>row(i+1,i+1));
const f=fixture(rows);
const slots=[...f.root.querySelectorAll('[data-prn]')];
console.log('MISSING-MARKDOWN slots='+slots.length+' pre='+!!f.root.querySelector('pre'));
check('fallback_first_paint_101_slots',slots.length===101);
check('fallback_keeps_order',slots[0]?.dataset.prn==='1' && slots.at(-1)?.dataset.prn==='101');
check('fallback_text_is_safe',f.root.querySelector('pre')?.textContent==='Synthetic final report');
check('fallback_panel_default',f.root.querySelector('.ptool-panel-header')?.getAttribute('aria-expanded')==='false');
const header=f.root.querySelector('.ptool-panel-header');
f.root.querySelector('.ptool-panel').classList.remove('collapsed');
header.setAttribute('aria-expanded','true'); header.focus();
f.owner.fullText='<synthetic>'; f.owner._lastRenderedLen=-1; f.paint();
check('fallback_repeat_retains_focused_panel',f.root.querySelector('.ptool-panel-header')===header
  && document.activeElement===header && header.getAttribute('aria-expanded')==='true');
check('fallback_repeat_preserves_all_slots',f.root.querySelectorAll('.ptool-turn > [data-prn]').length===101);
check('fallback_repeat_escapes_text',f.root.querySelector('pre')?.textContent==='<synthetic>'
  && !f.root.querySelector('pre synthetic'));
report();
"""

_ABORT = _SETUP + r"""
(async()=>{
  const f=fixture([]);
  Object.assign(f.owner,{taskId:'synthetic-task',cursor:0,workerActive:true,pollBusy:false});
  let handler, resolvePoll;
  featureRegistry.pushSubscribe=(_channel,_id,fn)=>{handler=fn;};
  featureRegistry.pushUnsubscribe=()=>{};
  const pending=new Promise(resolve=>{resolvePoll=resolve;});
  let response=pending;
  featureRegistry.Api={paper:{reportPoll:()=>response}};
  featureRegistry._applyReportEventRaw=events.createReportEventProjection({
    isActivePaper:()=>true,viewFor:()=>f.view,setPaperHash:()=>{},rememberSnapshot:()=>{},
    persistReviewVenue:()=>{},applyResolvedTitle:()=>{}});
  featureRegistry._paintReportFromState=()=>f.paint();
  runtime.attachReportPush(f.view,f.owner);
  handler({type:'aborted',seq:4,workerActive:false});
  check('abort_push_hint_visible',!!f.root.querySelector('.paper-report-stopped-banner')
    && !!f.root.querySelector('.paper-report-hint'));
  document.getElementById('outside').focus();
  resolvePoll({ok:true,json:async()=>({ok:true,status:'aborted',next_cursor:5,
    partial:'Synthetic authoritative partial',events:[],workerActive:false})});
  await new Promise(resolve=>process.nextTick(resolve));
  await new Promise(resolve=>process.nextTick(resolve));
  console.log('ABORT-REPLAY state='+f.owner.fullText+' DOM='+f.root.textContent.trim());
  check('abort_poll_state_updated',f.owner.fullText==='Synthetic authoritative partial');
  check('abort_poll_paints_partial',f.root.textContent.includes('Synthetic authoritative partial'));
  check('abort_poll_keeps_stopped_banner',!!f.root.querySelector('.paper-report-stopped-banner'));
  check('abort_poll_no_focus_theft',document.activeElement.id==='outside');
  // A later newer same-length snapshot is not a duplicate; an older page must
  // not overwrite it. The existing replay cursor remains the authority.
  response=Promise.resolve({ok:true,json:async()=>({ok:true,status:'aborted',next_cursor:6,
    partial:'Synthetic authoritative PARTIAL',events:[],workerActive:false})});
  await runtime.pollReportTask(f.view);
  check('abort_same_length_update_visible',f.root.textContent.includes('Synthetic authoritative PARTIAL'));
  f.owner._seqSeen=6;
  response=Promise.resolve({ok:true,json:async()=>({ok:true,status:'aborted',next_cursor:6,
    partial:'Synthetic stale data',events:[],workerActive:false})});
  await runtime.pollReportTask(f.view);
  check('abort_stale_poll_ignored',f.owner.fullText==='Synthetic authoritative PARTIAL'
    && f.root.textContent.includes('Synthetic authoritative PARTIAL'));
  report();
})().catch(error=>{console.error(error);process.exitCode=1;});
"""

_RESET = _SETUP + r"""
const f=fixture([row(1)]);
f.owner.fullText='Synthetic draft'; f.owner.contentStarted=true; f.paint();
const link=f.root.querySelector('#reportBodyContent a');
link.focus();
check('reset_precondition_focused',document.activeElement===link);
const apply=events.createReportEventProjection({isActivePaper:()=>true,viewFor:()=>f.view,
  setPaperHash:()=>{},rememberSnapshot:()=>{},persistReviewVenue:()=>{},applyResolvedTitle:()=>{}});
apply(f.owner,{type:'delta_reset',llmRound:7}); f.paint();
console.log('DELTA-RESET focused='+document.activeElement.tagName+' text='+f.root.textContent.trim());
check('reset_draft_removed',!f.root.textContent.includes('Synthetic draft'));
check('reset_focus_falls_back',document.activeElement===f.root);
f.owner.fullText='Other draft'; f.owner.contentStarted=true; f.paint();
document.getElementById('outside').focus();
apply(f.owner,{type:'delta_reset',llmRound:7}); f.paint();
check('reset_does_not_steal_focus',document.activeElement.id==='outside');
report();
"""


@pytest.mark.parametrize(('mode', 'body', 'count'), [
    ('report-final-missing', _FALLBACK, 7),
    ('report', _ABORT, 7),
    ('report', _RESET, 4),
], ids=['final-without-markdown', 'aborted-push-then-poll', 'reset-body-focus'])
def test_report_projection_keeps_fallback_stop_and_focus(mode, body, count):
    with compiled_typescript(QA, contents=_ENTRY) as bundle:
        output = run_harness(bundle, body, extra_targets=[os.fspath(REPORT), mode],
                             expect_pass=count, label='paper report '+mode)
        print('\n'.join(line for line in output.splitlines() if line.startswith(
            ('MISSING-MARKDOWN ', 'ABORT-REPLAY ', 'DELTA-RESET '))))


_BOUNDARIES = _SETUP + r"""
function legacy(n) { const result=row(n); delete result.llmRound; return result; }
// Missing llmRound uses a synthetic S<roundNum> group key. A surviving object
// must survive reorder; a same-number new object must not borrow its slot.
{
  const a=legacy(1), b=legacy(2), c=legacy(3), f=fixture([a,b,c]);
  const first=openAndFocus(f.root,1), survivor=openAndFocus(f.root,2);
  check('legacy_synthetic_group',survivor.group.dataset.llmRound==='S2');
  f.owner.toolRounds=[c,b,{...a,toolCallId:'replacement-1',query:'Replacement 1'}]; f.paint();
  check('legacy_reorder_survivor',slot(f.root,2)===survivor.slot && survivor.details.open
    && document.activeElement===survivor.summary);
  check('legacy_replace_no_transfer',slot(f.root,1)!==first.slot && !slot(f.root,1).querySelector('details').open);
}
// A duplicate synthetic group number is ambiguous, while a different unique
// group remains addressable by its own key and surviving object.
{
  const a=legacy(1), b=legacy(2), c=legacy(3), f=fixture([a,b,c]);
  const duplicate=openAndFocus(f.root,2), survivor=openAndFocus(f.root,3);
  f.owner.toolRounds=[a,b,{...b,toolCallId:'duplicate-2'},c]; f.paint();
  const duplicates=[...f.root.querySelectorAll('.ptool-turn > [data-prn="2"]')];
  check('legacy_duplicate_remounts',duplicates.length===2 && duplicates.every(item=>item!==duplicate.slot));
  check('legacy_duplicate_does_not_affect_unique',slot(f.root,3)===survivor.slot
    && survivor.details.open && document.activeElement===survivor.summary);
  f.owner.toolRounds=[a,b,c]; f.paint();
  check('legacy_resolved_duplicate_does_not_borrow',slot(f.root,2)!==duplicate.slot
    && !slot(f.root,2).querySelector('details').open);
}
// One missing member must not invalidate an otherwise uniquely identified
// sibling in the same real LLM batch. The missing member itself fails closed.
{
  const a=row(1), missing=row(2); delete missing.roundNum;
  const f=fixture([a,missing]), survivor=openAndFocus(f.root,1);
  const oldMissing=slot(f.root,'undefined'); oldMissing.querySelector('details').open=true;
  missing.query='Synthetic missing updated'; f.paint();
  check('missing_peer_group_retained',f.root.querySelector('.ptool-turn')===survivor.group);
  check('missing_peer_survivor_retained',slot(f.root,1)===survivor.slot && survivor.details.open
    && document.activeElement===survivor.summary);
  check('missing_peer_remounts',slot(f.root,'undefined')!==oldMissing
    && !slot(f.root,'undefined').querySelector('details').open);
}
// Nested cards may independently use data-prn; they are not round slots.
{
  const a=row(1), b=row(2); b.nestedPoll=true;
  const f=fixture([a,b]), survivor=openAndFocus(f.root,2);
  check('nested_poll_present',!!survivor.slot.querySelector('[data-prn="poll-nested"]'));
  b.query='Synthetic updated 2'; f.paint();
  check('nested_poll_does_not_remount',slot(f.root,2)===survivor.slot && survivor.details.open
    && document.activeElement===survivor.summary);
}
// Exact same rendered bytes do not prove a replacement is the same object.
{
  const a=row(1), b=row(2), f=fixture([a,b]);
  const survivor=openAndFocus(f.root,1), replaced=openAndFocus(f.root,2);
  survivor.summary.focus(); f.owner.toolRounds[1]={...b}; f.paint();
  check('identical_markup_replacement_remounts',slot(f.root,2)!==replaced.slot
    && !slot(f.root,2).querySelector('details').open);
  check('identical_markup_survivor_keeps_focus',slot(f.root,1)===survivor.slot
    && document.activeElement===survivor.summary);
}
// Even the same object cannot move its prior slot state to a different task
// address; the old DOM's data-prn is the immutable previous address.
{
  const a=row(1), b=row(2), f=fixture([a,b]);
  const survivor=openAndFocus(f.root,1), moved=openAndFocus(f.root,2);
  survivor.summary.focus(); b.roundNum=4; f.paint();
  check('changed_address_remounts',slot(f.root,4)!==moved.slot && !slot(f.root,4).querySelector('details').open);
  check('changed_address_preserves_peer',slot(f.root,1)===survivor.slot && document.activeElement===survivor.summary);
}
// An explicit presenter key remains an additional fence on the member even
// when the same object and task-local number continue.
{
  const a=row(1), b=row(2); b.externalKey='source-key-a';
  const f=fixture([a,b]), survivor=openAndFocus(f.root,1), changed=openAndFocus(f.root,2);
  survivor.summary.focus(); b.externalKey='source-key-b'; f.paint();
  check('presenter_key_change_remounts',slot(f.root,2)!==changed.slot && !slot(f.root,2).querySelector('details').open);
  check('presenter_key_change_preserves_peer',slot(f.root,1)===survivor.slot && document.activeElement===survivor.summary);
}
// A group supplied with an explicit key still needs both the key and a real
// surviving member; changing that key must not preserve the old group focus.
{
  const a=row(1), b=row(2); a.externalGroupKey='group-key-a';
  const f=fixture([a,b]), survivor=openAndFocus(f.root,1);
  b.query='Synthetic updated 2'; f.paint();
  check('presenter_group_key_same_retains',f.root.querySelector('.ptool-turn')===survivor.group
    && slot(f.root,1)===survivor.slot && document.activeElement===survivor.summary);
  a.externalGroupKey='group-key-b'; f.paint();
  check('presenter_group_key_change_remounts',f.root.querySelector('.ptool-turn')!==survivor.group
    && !survivor.summary.isConnected && document.activeElement===f.root);
}
report();
"""


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_member_reconciliation_boundaries(mode):
    with compiled_typescript(QA, contents=_ENTRY) as bundle:
        run_harness(bundle, _BOUNDARIES, extra_targets=[os.fspath(REPORT), mode],
                    expect_pass=19, label='paper member boundaries '+mode)


_LEGACY_NEGATIVE_CONTROLS = _SETUP + r"""
function legacy(n) { const result=row(n); delete result.llmRound; return result; }
// S2 is only a derived display address, never sufficient proof by itself.
// This exact singleton object can move while neighbours disappear and arrive.
{
  const a=legacy(1), b=legacy(2), c=legacy(3), f=fixture([a,b,c]);
  const retained=openAndFocus(f.root,2);
  f.owner.toolRounds=[b]; f.paint();
  check('same_object_survives_neighbour_removal',slot(f.root,2)===retained.slot
    && retained.details.open && document.activeElement===retained.summary);
  f.owner.toolRounds=[legacy(0),a,c,b,legacy(4)]; f.paint();
  check('same_object_survives_neighbour_insertion_and_move',slot(f.root,2)===retained.slot
    && retained.details.open && document.activeElement===retained.summary);
}
// Identical S2 and identical markup do not prove occurrence continuity.
{
  const a=legacy(1), b=legacy(2), c=legacy(3), f=fixture([a,b,c]);
  const old=openAndFocus(f.root,2);
  f.owner.toolRounds=[a,{...b},c]; f.paint();
  check('new_object_same_synthetic_key_remounts',slot(f.root,2)!==old.slot
    && !slot(f.root,2).querySelector('details').open && !old.summary.isConnected);
  check('replacement_does_not_inherit_focus',document.activeElement===f.root
    && !slot(f.root,2).contains(document.activeElement));
}
// Disappearance terminates continuity: later reinserting even the old object
// cannot resurrect a previously discarded DOM node or disclosure state.
{
  const a=legacy(1), b=legacy(2), c=legacy(3), f=fixture([a,b,c]);
  const old=openAndFocus(f.root,2);
  f.owner.toolRounds=[a,c]; f.paint();
  document.getElementById('outside').focus();
  f.owner.toolRounds=[a,b,c]; f.paint();
  check('removed_then_reinserted_object_remounts',slot(f.root,2)!==old.slot
    && !slot(f.root,2).querySelector('details').open);
  check('reinserted_object_does_not_steal_focus',document.activeElement.id==='outside');
}
// The same object reused across distinct messages or streams is not the same
// reader-owned occurrence, even when paper, number and text are identical.
{
  const a=legacy(1), b=legacy(2), f=fixture([a,b]), old=openAndFocus(f.root,2);
  if(mode==='qa') {
    featureRegistry._paperQAHistory=[{...f.owner,toolRounds:[a,b]}];
  } else {
    f.view.stream={...f.owner,toolRounds:[a,b],segments:[]};
  }
  f.paint();
  check('same_object_new_owner_remounts',slot(f.root,2)!==old.slot
    && !slot(f.root,2).querySelector('details').open && !old.summary.isConnected);
  check('same_object_new_owner_focus_safe',document.activeElement===f.root);
}
// Switching from a synthetic singleton to an actual LLM group changes the
// grouping boundary even though the projected round object remains the same.
{
  const a=legacy(1), b=legacy(2), f=fixture([a,b]), old=openAndFocus(f.root,2);
  b.llmRound=7; f.paint();
  check('synthetic_to_real_group_remounts',slot(f.root,2)!==old.slot
    && slot(f.root,2).closest('.ptool-turn').dataset.llmRound==='L7');
  check('synthetic_to_real_group_focus_safe',document.activeElement===f.root);
}
// A scoped synthetic label still cannot cross an attempt boundary, even if
// the very same mutable object is presented by the replacement attempt.
{
  const a=legacy(1), b=legacy(2); b.attemptId='synthetic-attempt-A';
  const f=fixture([a,b]), old=openAndFocus(f.root,2);
  check('scoped_synthetic_key',old.group.dataset.llmRound==='Asynthetic-attempt-A|S2');
  b.attemptId='synthetic-attempt-B'; f.paint();
  check('synthetic_attempt_change_remounts',slot(f.root,2)!==old.slot
    && !slot(f.root,2).querySelector('details').open && document.activeElement===f.root);
}
// A synthetic label is not a durable parent identity: if a prior S2 wrapper
// contains another member too, it cannot be retained merely because b survives.
{
  const a=legacy(1), b=legacy(2), f=fixture([a,b]), old=openAndFocus(f.root,2);
  old.group.appendChild(slot(f.root,1));
  a.query='Synthetic neighbour changed'; f.paint();
  check('synthetic_aggregate_is_not_a_stable_parent',slot(f.root,2).closest('.ptool-turn')!==old.group
    && slot(f.root,2)!==old.slot && !old.summary.isConnected);
  check('synthetic_aggregate_focus_safe',document.activeElement===f.root);
}
// Repeating exactly the same object makes its task-local address ambiguous;
// neither resulting occurrence inherits its old slot, while an independent
// unique neighbour retains its own focus and disclosure state.
{
  const a=legacy(1), b=legacy(2), c=legacy(3), f=fixture([a,b,c]);
  const old=openAndFocus(f.root,2), neighbour=openAndFocus(f.root,3);
  f.owner.toolRounds=[a,b,b,c]; f.paint();
  const duplicates=[...f.root.querySelectorAll('.ptool-turn > [data-prn="2"]')];
  check('same_object_duplicate_fails_closed',duplicates.length===2
    && duplicates.every(item=>item!==old.slot && !item.querySelector('details').open));
  check('duplicate_does_not_disturb_unique_neighbour',slot(f.root,3)===neighbour.slot
    && neighbour.details.open && document.activeElement===neighbour.summary);
}
report();
"""


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_synthetic_group_identity_negative_controls(mode):
    with compiled_typescript(QA, contents=_ENTRY) as bundle:
        run_harness(bundle, _LEGACY_NEGATIVE_CONTROLS, extra_targets=[os.fspath(REPORT), mode],
                    expect_pass=16, label='synthetic group identity '+mode)
