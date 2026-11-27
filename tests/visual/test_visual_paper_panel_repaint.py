"""Offline Chromium regression for Paper tool-panel reader state on real event projections.

The companion disclosure fixture supplies authored group/paper presenters and ordered
source CSS. Inputs are synthetic; the context blocks every network request.
"""
from __future__ import annotations

import json
from pathlib import Path

import pytest

from tests._runtime_sections import ROOT, native_module_path
from tests.visual.test_visual_paper_tool_panel_disclosure import (
    _SETUP, application_css, report_source,
)


@pytest.fixture(scope='module')
def owners(tmp_path_factory):
    entry = tmp_path_factory.mktemp('paper-panel-events') / 'owners.ts'
    paths = [
        'frontend/src/conversation/ui/tool-groups/index.ts',
        'frontend/src/conversation/ui/segment-timeline/index.ts',
        'frontend/src/conversation/presentation/tool-execution-groups.ts',
        'frontend/src/features/paper/report-events.ts',
        'frontend/src/conversation/ui/tool-execution-disclosure.ts',
        'frontend/src/conversation/ui/rich-card-reconciliation.ts',
        'frontend/src/features/paper/qa.ts',
        'frontend/src/features/paper/recommend.ts',
        'frontend/src/feature-registry.ts',
        'frontend/src/html-safety.ts',
        'frontend/src/features/paper/push-transport.ts',
    ]
    source = '\n'.join('export * from ' + json.dumps(str(ROOT / name)) + ';' for name in paths)
    source += '\nexport {attachReportPush} from ' + json.dumps(str(ROOT /
        'frontend/src/features/paper/report-runtime.ts')) + ';'
    entry.write_text(source, encoding='utf-8')
    return Path(native_module_path('.native/paper-panel-events.js', entry)).read_text(encoding='utf-8')

pytestmark = pytest.mark.visual

MODES = ['chat', 'recommend', 'qa', 'report', 'report-timeline',
         'report-final', 'report-final-timeline']


def _page(browser, owners, application_css, report_source, mode, *, count=4, theme='light', width=1180):
    context = browser.new_context(viewport={'width': width, 'height': 1000}, offline=True,
                                  service_workers='block', reduced_motion='reduce', office=True)
    requests = []
    context.route('**/*', lambda route: (requests.append(route.request.url), route.abort()))
    page = context.new_page()
    errors = []
    page.on('pageerror', lambda error: errors.append(str(error)))
    page.set_content('<!doctype html><html><head></head><body></body></html>')
    page.evaluate('(theme)=>document.documentElement.dataset.theme=theme', theme)
    page.add_style_tag(content=application_css)
    page.add_style_tag(content='body{display:block;height:auto;overflow:auto}'
        '#fixture .paper-mode-container{display:block;position:static;height:auto}'
        '#fixture .paper-body{height:auto;min-height:0}'
        '#fixture .paper-right,#fixture .paper-left{display:block;min-width:0}'
        '#fixture .paper-tab-panel{display:block;height:auto}'
        '#fixture .paper-pdf-container{display:block;height:auto}')
    page.add_script_tag(content=owners)
    # Surface synthetic live output through the same injected row port, so a
    # status/content update with unchanged round counts cannot pass unnoticed.
    needle = "+'<button type=\"button\" class=\"fixture-action\""
    assert needle in _SETUP
    setup = _SETUP.replace(needle, "+'<span class=\"fixture-output\">'+escapeHtml(String(r.toolContent||''))+'</span><button type=\"button\" class=\"fixture-action\"")
    # The retained presenter's renderer is an injected lexical port, not a
    # global. Expose only a test setter for its explicit unavailable branch.
    assert 'return {paint:_paintReportFromState};' in setup
    setup = setup.replace('return {paint:_paintReportFromState};',
        'return {paint:_paintReportFromState,setRenderer:(value)=>{renderMarkdown=value}};')
    setup = setup.replace('window.paintReport = ()=>report.paint(view);',
        'window.paintReport = ()=>report.paint(view); window.setReportRenderer=report.setRenderer;')
    page.evaluate(setup, {'mode': mode, 'reportSource': report_source, 'count': count})
    page.evaluate(r"""mode => {
      const handlers = window.fixtureHandlers = new Map();
      featureRegistry.pushSubscribe = (_channel, id, handler) => handlers.set(id, handler);
      featureRegistry.pushUnsubscribe = (_channel, id) => handlers.delete(id);
      featureRegistry._activePaperId = 'synthetic-paper-A';
      featureRegistry.Api = {paper:{
        qaPoll:()=>new Promise(()=>{}), reportPoll:()=>new Promise(()=>{}),
      }};
      if (mode === 'qa') {
        renderPaperQA();
        void pollQATask('qa-task',featureRegistry._paperQAHistory[0],'synthetic-paper-A');
      }
      if (mode.startsWith('report')) {
        window.applySyntheticReport = createReportEventProjection({
          isActivePaper:()=>true, viewFor:()=>window.reportView,
          setPaperHash:()=>{}, rememberSnapshot:()=>{}, persistReviewVenue:()=>{},
          applyResolvedTitle:()=>{},
        });
        reportStream.paperId = 'synthetic-paper-A';
        reportStream.taskId = 'report-task';
        reportStream.workerActive = true;
        // Rebind the already-mounted synthetic view to this paper before the
        // reader makes a choice; production sets paperId before first paint.
        reportStream._lastRenderedLen = -1;
        paintReport();
        featureRegistry._applyReportEventRaw = applySyntheticReport;
        featureRegistry._paintReportFromState = paintReport;
        attachReportPush(reportView, reportStream);
      }
      window.sendSyntheticDelta = () => {
        if (mode === 'qa') {
          fixtureHandlers.get('qa-task')({type:'delta', seq:1, delta:' synthetic delta'});
        } else if (mode.startsWith('report')) {
          fixtureHandlers.get('report-task')({type:'delta', seq:1, delta:' synthetic delta', llmRound:101});
        } else if (mode === 'recommend') {
          applyRecommendEvent(recStream, {type:'tool_start', roundNum:102,
            toolName:'read_files', toolCallId:'call102', query:'Synthetic read 102', attentionKind:'routine'});
          applyRecommendEvent(recStream, {type:'tool_done', roundNum:102});
          paintRecommendNow();
        } else {
          fixtureRows.push({roundNum:102,toolCallId:'call102',toolName:'read_files',
            query:'Synthetic read 102',llmRound:102,status:'done',attentionKind:'routine'});
          paintAgain();
        }
      };
    }""", mode)
    return context, page, requests, errors


def _header_ax(context, page):
    session = context.new_cdp_session(page)
    root = session.send('DOM.getDocument')['root']['nodeId']
    node = session.send('DOM.querySelector', {'nodeId': root,
        'selector': '.ptool-panel > .ptool-panel-header'})['nodeId']
    nodes = session.send('Accessibility.getPartialAXTree', {'nodeId': node, 'fetchRelatives': False})['nodes']
    return next(row for row in nodes if not row.get('ignored'))


def _expanded_ax(node):
    properties = {prop['name']: prop['value']['value'] for prop in node.get('properties', [])}
    return node.get('role', {}).get('value'), properties.get('expanded'), properties.get('focused')


@pytest.mark.parametrize('mode', MODES)
def test_delta_keeps_same_focused_expanded_panel_in_dom_and_ax(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel > .ptool-panel-header')
        header.focus(); header.press('Enter')
        assert header.get_attribute('aria-expanded') == 'true'
        page.evaluate('window.previousHeader=document.querySelector(".ptool-panel-header")')
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        page.evaluate('sendSyntheticDelta()')
        observed = page.evaluate("""() => ({
          same: document.querySelector('.ptool-panel-header') === previousHeader,
          focused: document.activeElement === previousHeader,
          expanded: document.querySelector('.ptool-panel-header')?.getAttribute('aria-expanded'),
          bodyVisible: getComputedStyle(document.querySelector('.ptool-panel-body')).display !== 'none',
        })""")
        print(f'REPAINT {mode} {observed} AX={_expanded_ax(_header_ax(context,page))}')
        assert observed == {'same':True, 'focused':True, 'expanded':'true', 'bodyVisible':True}
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-timeline', 'report-final', 'report-final-timeline'])
def test_101_rounds_remain_reachable_after_real_delta(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode, count=101)
    try:
        panel = page.locator('.ptool-panel')
        header = panel.locator(':scope > .ptool-panel-header')
        header.focus(); header.press('Enter')
        page.evaluate('sendSyntheticDelta()')
        assert header.get_attribute('aria-expanded') == 'true'
        assert panel.locator('[data-prn]').count() == 101
        for number in (1, 101):
            item = panel.locator(f'[data-prn="{number}"] .fixture-action')
            item.scroll_into_view_if_needed()
            assert item.is_visible()
            item.focus()
            assert item.evaluate('(node)=>document.activeElement===node')
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-timeline', 'report-final', 'report-final-timeline'])
@pytest.mark.parametrize('theme,width', [('light',390), ('light',1180), ('dark',390), ('dark',1180)])
def test_repaint_never_steals_focus_after_reader_moves(browser, owners, application_css, report_source,
                                                       mode, theme, width):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode,
                                             theme=theme, width=width)
    try:
        header = page.locator('.ptool-panel-header')
        header.focus(); header.press('Space')
        outside = page.locator('#after-panel'); outside.focus()
        page.evaluate('sendSyntheticDelta(); sendSyntheticDelta()')  # same seq: replay deduplicated
        assert outside.evaluate('(node)=>document.activeElement===node')
        assert header.get_attribute('aria-expanded') == 'true'
        projection = page.evaluate("""mode => mode === 'qa'
          ? featureRegistry._paperQAHistory[0].content : reportStream.fullText""", mode)
        assert projection.count(' synthetic delta') == 1
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['report', 'report-timeline'])
def test_live_report_done_and_postpass_retain_the_same_panel(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header')
        header.focus(); header.press('Enter')
        page.evaluate('window.previousHeader=document.querySelector(".ptool-panel-header")')
        page.evaluate("""() => fixtureHandlers.get('report-task')({type:'done',seq:1,
          report:'Synthetic final body',workerActive:true})""")
        assert page.evaluate("document.querySelector('.ptool-panel-header')===previousHeader")
        assert header.get_attribute('aria-expanded') == 'true'
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        page.evaluate("""() => fixtureHandlers.get('report-task')({type:'delta',seq:2,
          delta:' synthetic postpass',llmRound:101})""")
        assert page.evaluate("document.querySelector('.ptool-panel-header')===previousHeader")
        assert header.get_attribute('aria-expanded') == 'true'
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        assert 'synthetic postpass' in page.locator('.paper-report-article').inner_text()
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-timeline', 'report-final', 'report-final-timeline'])
def test_new_paper_or_stream_never_inherits_old_reader_choice(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header')
        header.focus(); header.press('Enter')
        page.evaluate('window.previousHeader=document.querySelector(".ptool-panel-header")')
        page.locator('#after-panel').focus()
        page.evaluate("""mode => {
          if (mode === 'qa') {
            featureRegistry._activePaperId='synthetic-paper-B';
            const old=featureRegistry._paperQAHistory[0];
            featureRegistry._paperQAHistory=[{...old,toolRounds:old.toolRounds.map(row=>({...row}))}];
            renderPaperQA();
          } else {
            reportView.stream={...reportStream, paperId:'synthetic-paper-B',
              toolRounds:reportStream.toolRounds.map(row=>({...row})),
              segments:reportStream.segments.map(row=>({...row})),
              _lastRenderedLen:-1, _lastRenderedStatus:'', _lastToolKey:''};
            paintReport();
          }
        }""", mode)
        assert page.locator('#after-panel').evaluate('(node)=>document.activeElement===node')
        assert not page.evaluate("document.querySelector('.ptool-panel-header')===previousHeader")
        assert page.locator('.ptool-panel-header').get_attribute('aria-expanded') == 'false'
        assert _expanded_ax(_header_ax(context, page))[0:2] == ('button', False)
        assert not requests and not errors
    finally:
        context.close()


def test_qa_same_named_messages_delete_and_reset_do_not_transfer_state(browser, owners, application_css, report_source):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, 'qa')
    try:
        page.evaluate("""() => {
          const first=featureRegistry._paperQAHistory[0];
          featureRegistry._paperQAHistory.push({...first,toolRounds:first.toolRounds.map(row=>({...row}))});
          renderPaperQA();
        }""")
        headers = page.locator('.ptool-panel-header')
        assert headers.count() == 2
        headers.nth(0).focus(); headers.nth(0).press('Enter')
        assert headers.nth(1).get_attribute('aria-expanded') == 'false'
        page.evaluate('window.previousHeader=document.querySelector(".ptool-panel-header")')
        page.evaluate('featureRegistry._paperQAHistory.shift(); renderPaperQA()')
        assert page.locator('.ptool-panel-header').count() == 1
        assert page.locator('.ptool-panel-header').get_attribute('aria-expanded') == 'false'
        assert not page.evaluate("document.querySelector('.ptool-panel-header')===previousHeader")
        assert page.locator('#paperQAMessages').evaluate('(node)=>document.activeElement===node')
        page.evaluate('featureRegistry._paperQAHistory=[]; renderPaperQA()')
        assert page.locator('.ptool-panel').count() == 0
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['report', 'report-timeline'])
def test_report_stop_and_tool_removal_have_safe_focus_fallback(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header')
        header.focus(); header.press('Enter')
        page.evaluate("""() => fixtureHandlers.get('report-task')({type:'aborted',seq:1,
          partial:'Synthetic partial',workerActive:false})""")
        assert page.locator('.paper-report-stopped-banner').count() == 1
        assert page.locator('.ptool-panel').count() == 0
        assert page.locator('#paperReportContent').evaluate('(node)=>document.activeElement===node')
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-timeline'])
def test_delta_reset_drops_old_draft_without_collapsing_tools(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header')
        header.focus(); header.press('Enter')
        page.evaluate('sendSyntheticDelta()')
        target = page.locator('#paperQAMessages' if mode == 'qa' else '#paperReportContent')
        assert ' synthetic delta' in target.text_content()
        page.evaluate("""mode => fixtureHandlers.get(mode==='qa'?'qa-task':'report-task')
          ({type:'delta_reset',seq:2,llmRound:101})""", mode)
        assert header.get_attribute('aria-expanded') == 'true'
        assert header.evaluate('(node)=>document.activeElement===node')
        assert ' synthetic delta' not in target.text_content()
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['report', 'report-timeline', 'report-final', 'report-final-timeline'])
def test_tool_result_updates_when_counts_and_body_are_unchanged(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header')
        header.focus(); header.press('Enter')
        output = page.locator('[data-prn="1"] .fixture-output')
        assert output.text_content() == ''
        page.evaluate("""() => fixtureHandlers.get('report-task')({type:'tool_done',seq:1,
          roundNum:1, toolContent:'Synthetic changed output'})""")
        assert output.text_content() == 'Synthetic changed output'
        assert header.get_attribute('aria-expanded') == 'true'
        assert header.evaluate('(node)=>document.activeElement===node')
        assert not requests and not errors
    finally:
        context.close()


def test_qa_retains_surviving_same_named_message_when_an_earlier_one_is_removed(browser, owners, application_css, report_source):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, 'qa')
    try:
        page.evaluate("""() => {
          const first=featureRegistry._paperQAHistory[0];
          featureRegistry._paperQAHistory.push({...first,toolRounds:first.toolRounds.map(row=>({...row}))});
          renderPaperQA();
        }""")
        headers = page.locator('.ptool-panel-header')
        headers.nth(1).focus(); headers.nth(1).press('Enter')
        page.evaluate('window.previousHeader=document.querySelectorAll(".ptool-panel-header")[1]')
        page.evaluate('featureRegistry._paperQAHistory.shift(); renderPaperQA()')
        assert page.locator('.ptool-panel-header').count() == 1
        assert page.evaluate("document.querySelector('.ptool-panel-header')===previousHeader")
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-timeline'])
def test_new_active_tool_gets_presenter_state_and_safe_focus_fallback(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header')
        header.focus(); header.press('Enter')
        page.evaluate("""mode => fixtureHandlers.get(mode==='qa'?'qa-task':'report-task')({
          type:'tool_start',seq:1,roundNum:5,llmRound:5,toolName:'read_files',
          toolCallId:'same-name-tool',query:'Synthetic new tool',attentionKind:'routine'})""", mode)
        panel = page.locator('.ptool-panel')
        assert panel.get_attribute('data-attention') == 'active'
        assert panel.locator(':scope > .ptool-panel-header').get_attribute('aria-expanded') is None
        assert panel.locator('.ptool-panel-body').is_visible()
        fallback = page.locator('#paperQAMessages' if mode == 'qa' else '#paperReportContent')
        assert fallback.evaluate('(node)=>document.activeElement===node')
        page.evaluate("""mode => fixtureHandlers.get(mode==='qa'?'qa-task':'report-task')
          ({type:'tool_done',seq:2,roundNum:5})""", mode)
        assert panel.locator('[data-prn]').count() == 5
        assert panel.locator(':scope > .ptool-panel-header').get_attribute('aria-expanded') == 'false'
        assert fallback.evaluate('(node)=>document.activeElement===node')
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['report', 'report-timeline', 'report-final', 'report-final-timeline'])
def test_mutated_stream_paper_identity_does_not_inherit_disclosure(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header')
        header.focus(); header.press('Enter')
        page.evaluate('window.previousHeader=document.querySelector(".ptool-panel-header")')
        page.locator('#after-panel').focus()
        page.evaluate("""() => {
          reportStream.paperId='synthetic-paper-B';
          reportStream.fullText += ' different paper';
          paintReport();
        }""")
        assert page.locator('#after-panel').evaluate('(node)=>document.activeElement===node')
        assert not page.evaluate("document.querySelector('.ptool-panel-header')===previousHeader")
        assert page.locator('.ptool-panel-header').get_attribute('aria-expanded') == 'false'
        assert not requests and not errors
    finally:
        context.close()


def test_qa_repaint_replaces_quote_action_without_leaving_old_query_callback(browser, owners, application_css, report_source):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, 'qa')
    try:
        page.evaluate("""() => {
          featureRegistry.renderMarkdown=text=>'<blockquote>'+escapeHtml(text)+'</blockquote>';
          featureRegistry._paperQAHistory[0].content='Synthetic original quote';
          renderPaperQA();
          window.oldEvidence=document.querySelector('.paper-evidence-action button');
        }""")
        assert page.locator('.paper-evidence-action button').count() == 1
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        page.evaluate('sendSyntheticDelta()')
        assert page.locator('.paper-evidence-action button').count() == 1
        assert page.evaluate('!oldEvidence.isConnected')
        assert page.locator('.paper-qa-msg-content blockquote').text_content() == \
            'Synthetic original quote synthetic delta'
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_duplicate_tool_names_and_call_ids_do_not_transfer_nested_state(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        page.evaluate("""mode => {
          const rounds=mode==='qa'?featureRegistry._paperQAHistory[0].toolRounds:reportStream.toolRounds;
          rounds[0].toolCallId=rounds[1].toolCallId='same-call';
          rounds[0].query=rounds[1].query='same synthetic query';
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        summary = page.locator('[data-prn="2"] details summary')
        summary.focus(); summary.press('Space')
        assert not page.locator('[data-prn="2"] details').evaluate('(node)=>node.open')
        page.evaluate('window.previousSummary=document.querySelector(\'[data-prn="2"] summary\')')
        page.evaluate("""mode => {
          const rounds=mode==='qa'?featureRegistry._paperQAHistory[0].toolRounds:reportStream.toolRounds;
          rounds.shift();
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        assert page.evaluate("document.querySelector('[data-prn=\"2\"] summary')===previousSummary")
        assert not page.locator('[data-prn="2"] details').evaluate('(node)=>node.open')
        assert summary.evaluate('(node)=>document.activeElement===node')
        assert page.locator('[data-prn]').count() == 3
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-timeline', 'report-final', 'report-final-timeline'])
def test_removed_focused_owner_falls_back_to_view_not_a_new_panel(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        page.evaluate("""mode => {
          if (mode==='qa') {
            const old=featureRegistry._paperQAHistory[0];
            featureRegistry._activePaperId='synthetic-paper-B';
            featureRegistry._paperQAHistory=[{...old,toolRounds:old.toolRounds.map(r=>({...r}))}];
            renderPaperQA();
          } else {
            reportStream.paperId='synthetic-paper-B';
            reportStream.fullText += ' scope change';
            paintReport();
          }
        }""", mode)
        fallback = page.locator('#paperQAMessages' if mode == 'qa' else '#paperReportContent')
        assert fallback.evaluate('(node)=>document.activeElement===node')
        assert page.locator('.ptool-panel-header').get_attribute('aria-expanded') == 'false'
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_focus_moved_during_removal_is_not_restolen(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        page.evaluate("""() => document.querySelector('.ptool-panel-header').addEventListener('blur',
          () => document.getElementById('after-panel').focus(), {once:true})""")
        page.evaluate("""mode => {
          if (mode==='qa') {featureRegistry._paperQAHistory=[]; renderPaperQA();}
          else fixtureHandlers.get('report-task')({type:'aborted',seq:1,partial:'Stopped',workerActive:false});
        }""", mode)
        assert page.locator('#after-panel').evaluate('(node)=>document.activeElement===node')
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_batch_identity_survives_first_round_deletion_and_late_sibling(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds=owner.toolRounds.slice(0,2);
          owner.toolRounds.forEach(row=>row.llmRound=7);
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        batch = page.locator('.ptool-turn').first
        batch_head = batch.locator(':scope > .ptool-turn-head')
        if batch_head.get_attribute('aria-expanded') == 'false':
            batch_head.focus(); batch_head.press('Enter')
        summary = page.locator('[data-prn="2"] summary'); summary.focus(); summary.press('Space')
        page.evaluate('window.previousSummary=document.querySelector(\'[data-prn="2"] summary\')')
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds.shift();
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        assert page.evaluate("document.querySelector('[data-prn=\"2\"] summary')===previousSummary")
        assert not page.locator('[data-prn="2"] details').evaluate('(node)=>node.open')
        assert summary.evaluate('(node)=>document.activeElement===node')
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds.push({roundNum:5,llmRound:7,toolName:'read_files',toolCallId:'late',
            query:'same synthetic query',status:'done',attentionKind:'routine'});
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        assert page.evaluate("document.querySelector('[data-prn=\"2\"] summary')===previousSummary")
        assert not page.locator('[data-prn="2"] details').evaluate('(node)=>node.open')
        assert summary.evaluate('(node)=>document.activeElement===node')
        assert page.locator('[data-prn]').count() == 2
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_ambiguous_repeated_batch_key_does_not_inherit_a_siblings_choice(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds=owner.toolRounds.slice(0,3);
          owner.toolRounds[0].llmRound=1; owner.toolRounds[1].llmRound=2; owner.toolRounds[2].llmRound=1;
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        first = page.locator('[data-prn="1"] summary'); first.focus(); first.press('Space')
        assert not page.locator('[data-prn="1"] details').evaluate('(node)=>node.open')
        assert page.locator('[data-prn="3"] details').evaluate('(node)=>node.open')
        page.evaluate('window.previousSummary=document.querySelector(\'[data-prn="1"] summary\')')
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds.shift();
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        assert page.locator('[data-prn="3"] details').evaluate('(node)=>node.open')
        assert not page.evaluate("document.querySelector('[data-prn=\"3\"] summary')===previousSummary")
        fallback = page.locator('#paperQAMessages' if mode == 'qa' else '#paperReportContent')
        assert fallback.evaluate('(node)=>document.activeElement===node')
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-timeline'])
def test_real_ordered_replay_of_101_tools_then_push_preserves_ax_and_endpoints(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        page.evaluate("""mode => {
          const state=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          state.toolRounds=[]; state._seqSeen=-1;
          if(mode!=='qa') state.segments=[];
          const events=[];
          for(let n=1;n<=101;n++) {
            events.push({seq:events.length,type:'tool_start',roundNum:n,llmRound:n,
              toolName:'read_files',toolCallId:'synthetic-call-'+n,query:'Synthetic read '+n,attentionKind:'routine'});
            events.push({seq:events.length,type:'tool_done',roundNum:n,toolContent:'synthetic output '+n});
          }
          const apply=mode==='qa'?((_state,event)=>applyQAEvent(state,event)):applySyntheticReport;
          window.replayReceipt=taskReplayIngestPage(state,{events,next_cursor:events.length},apply,0);
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        assert page.evaluate('replayReceipt.accepted') == 202
        panel = page.locator('.ptool-panel'); header = panel.locator(':scope > .ptool-panel-header')
        assert panel.locator('[data-prn]').count() == 101
        header.focus(); header.press('Enter')
        page.evaluate('window.previousHeader=document.querySelector(".ptool-panel-header")')
        page.evaluate("""mode => fixtureHandlers.get(mode==='qa'?'qa-task':'report-task')
          ({type:'delta',seq:202,delta:' replay followed by push',llmRound:101})""", mode)
        assert page.evaluate("document.querySelector('.ptool-panel-header')===previousHeader")
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        for number in (1, 101):
            item = panel.locator(f'[data-prn="{number}"] .fixture-action')
            item.scroll_into_view_if_needed()
            assert item.is_visible()
            assert item.get_attribute('aria-label') == f'Open synthetic evidence {number}'
            item.focus()
            assert item.evaluate('(node)=>document.activeElement===node')
            nodes = context.new_cdp_session(page).send('Accessibility.getFullAXTree')['nodes']
            assert f'Open synthetic evidence {number}' in {
                node.get('name', {}).get('value') for node in nodes
                if not node.get('ignored') and node.get('role', {}).get('value') == 'button'}
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_unsafe_tool_text_remains_text_during_reconciliation(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        page.evaluate("""mode => fixtureHandlers.get(mode==='qa'?'qa-task':'report-task')({
          type:'tool_done',seq:1,roundNum:1,toolContent:'</span><img src=x onerror=alert(1)>'})""", mode)
        output = page.locator('[data-prn="1"] .fixture-output')
        assert output.text_content() == '</span><img src=x onerror=alert(1)>'
        assert output.locator('img').count() == 0
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_unique_group_reorder_preserves_its_own_focused_control(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        summary = page.locator('[data-prn="2"] summary'); summary.focus(); summary.press('Space')
        page.evaluate('window.previousSummary=document.querySelector(\'[data-prn="2"] summary\')')
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds.reverse();
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        assert page.evaluate("document.querySelector('[data-prn=\"2\"] summary')===previousSummary")
        assert not page.locator('[data-prn="2"] details').evaluate('(node)=>node.open')
        assert summary.evaluate('(node)=>document.activeElement===node')
        assert page.locator('[data-prn]').count() == 4
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_duplicate_round_ids_fail_closed_without_stealing_moved_focus(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds=owner.toolRounds.slice(0,3);
          owner.toolRounds[0].llmRound=1; owner.toolRounds[1].llmRound=2;
          owner.toolRounds[2].llmRound=1; owner.toolRounds[2].roundNum=1;
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        first = page.locator('[data-prn="1"] summary').first
        first.focus(); first.press('Space')
        page.evaluate('window.previousSummary=document.querySelector(\'[data-prn="1"] summary\')')
        page.locator('#after-panel').focus()
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds.shift();
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        assert page.locator('#after-panel').evaluate('(node)=>document.activeElement===node')
        assert page.locator('[data-prn="1"] details').evaluate('(node)=>node.open')
        assert not page.evaluate("document.querySelector('[data-prn=\"1\"] summary')===previousSummary")
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_missing_round_identity_remounts_instead_of_guessing(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          owner.toolRounds=[{toolName:'read_files',toolCallId:'missing-round',llmRound:7,
            query:'Synthetic missing identity',status:'done',attentionKind:'routine'}];
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        summary = page.locator('.ptool-panel-body summary'); summary.focus(); summary.press('Space')
        page.evaluate('window.previousSummary=document.querySelector(".ptool-panel-body summary")')
        page.evaluate('sendSyntheticDelta()')
        assert not page.evaluate("document.querySelector('.ptool-panel-body summary')===previousSummary")
        assert page.locator('.ptool-panel-body details').evaluate('(node)=>node.open')
        fallback = page.locator('#paperQAMessages' if mode == 'qa' else '#paperReportContent')
        assert fallback.evaluate('(node)=>document.activeElement===node')
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_same_round_number_replacement_cannot_inherit_old_object_state(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        summary = page.locator('[data-prn="2"] summary'); summary.focus(); summary.press('Space')
        page.evaluate('window.previousSummary=document.querySelector(\'[data-prn="2"] summary\')')
        page.evaluate("""mode => {
          const owner=mode==='qa'?featureRegistry._paperQAHistory[0]:reportStream;
          // Keep the same round number and visible markup but replace its
          // projected occurrence. A position or HTML-only cache cannot prove identity.
          owner.toolRounds[1]={...owner.toolRounds[1],toolCallId:'different-occurrence'};
          if(mode==='qa') renderPaperQA(); else paintReport();
        }""", mode)
        assert not page.evaluate("document.querySelector('[data-prn=\"2\"] summary')===previousSummary")
        assert page.locator('[data-prn="2"] details').evaluate('(node)=>node.open')
        fallback = page.locator('#paperQAMessages' if mode == 'qa' else '#paperReportContent')
        assert fallback.evaluate('(node)=>document.activeElement===node')
        assert page.locator('.ptool-panel-header').get_attribute('aria-expanded') == 'true'
        assert not requests and not errors
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report'])
def test_settlement_does_not_leave_focus_in_a_newly_hidden_panel_body(browser, owners, application_css, report_source, mode):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, mode)
    try:
        page.evaluate("""mode => fixtureHandlers.get(mode==='qa'?'qa-task':'report-task')({
          type:'tool_start',seq:1,roundNum:5,llmRound:5,toolName:'read_files',
          toolCallId:'active-5',query:'Synthetic active tool',attentionKind:'routine'})""", mode)
        action = page.locator('[data-prn="5"] .fixture-action')
        action.focus(); assert action.evaluate('(node)=>document.activeElement===node')
        page.evaluate("""mode => fixtureHandlers.get(mode==='qa'?'qa-task':'report-task')
          ({type:'tool_done',seq:2,roundNum:5})""", mode)
        panel = page.locator('.ptool-panel')
        assert panel.locator(':scope > .ptool-panel-header').get_attribute('aria-expanded') == 'false'
        assert not panel.locator('.ptool-panel-body').is_visible()
        assert _expanded_ax(_header_ax(context, page)) == ('button', False, True)
        assert not requests and not errors
    finally:
        context.close()


def test_report_missing_markdown_renderer_falls_back_without_stranded_focus(browser, owners, application_css, report_source):
    context, page, requests, errors = _page(browser, owners, application_css, report_source, 'report-final')
    try:
        header = page.locator('.ptool-panel-header'); header.focus(); header.press('Enter')
        page.evaluate('window.previousHeader=document.querySelector(".ptool-panel-header")')
        page.evaluate("""() => {setReportRenderer(null); reportStream.fullText='<synthetic>';
          reportStream._lastRenderedLen=-1; paintReport();}""")
        assert page.locator('#paperReportContent pre').text_content() == '<synthetic>'
        assert page.locator('#paperReportContent pre synthetic').count() == 0
        assert page.evaluate('document.querySelector(".ptool-panel-header")===previousHeader')
        assert _expanded_ax(_header_ax(context, page)) == ('button', True, True)
        assert page.locator('.ptool-panel [data-prn]').count() == 4
        assert not requests and not errors
    finally:
        context.close()
