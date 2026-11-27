"""Offline Chromium: the shared tool-panel disclosure in chat and Paper.

The page is synthetic, but the panel, Paper QA/recommend presenters, retained
report presenter, delegated click handler, reconciliation and ordered application
CSS are the authored owners. No server, model, user data or credentials are used.
"""
from __future__ import annotations

import json
from pathlib import Path

import pytest

from tests._runtime_sections import ROOT, native_module_path

pytestmark = pytest.mark.visual


@pytest.fixture(scope='module')
def owners(tmp_path_factory):
    entry = tmp_path_factory.mktemp('paper-panel-entry') / 'owners.ts'
    entry.write_text('\n'.join('export * from ' + json.dumps(str(ROOT / name)) + ';' for name in [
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
    ]), encoding='utf-8')
    return Path(native_module_path('.native/paper-tool-panel-disclosure.js', entry)).read_text(encoding='utf-8')


@pytest.fixture(scope='module')
def application_css():
    folder = ROOT / 'frontend/src/styles/application'
    manifest = json.loads((folder / 'manifest.json').read_text(encoding='utf-8'))
    return ''.join((folder / section['path']).read_text(encoding='utf-8')
                   for section in manifest['sections'])


@pytest.fixture(scope='module')
def report_source():
    return (ROOT / 'frontend/src/runtime/sections/paper/report.js').read_text(encoding='utf-8')


_SETUP = r"""({mode, reportSource, count}) => {
  const main = document.createElement('main');
  main.id = 'fixture';
  document.body.append(main);
  const rows = window.fixtureRows = Array.from({length:count}, (_, i) => i + 1).map(n => ({
    roundNum:n, toolCallId:'call'+n, toolName:'read_files', query:'Synthetic read '+n,
    llmRound:n, status:'done', attentionKind:'routine',
  }));
  const ports = {text:(key, values={})=>key+' '+(values.n ?? ''),
    icon:()=>'<svg width="16" height="16" aria-hidden="true"></svg>',
    markdown:value=>'<p>'+escapeHtml(value)+'</p>', cleanTranslation:value=>value,
    renderLine:r=>'<div class="ptool-line"><details open><summary>Evidence '+r.roundNum+'</summary>'
      +'<button type="button" class="fixture-action" aria-label="Open synthetic evidence '+r.roundNum+'">Open synthetic evidence</button></details></div>',
    renderSwarm:()=>null, renderProgram:()=>'', debugEnabled:()=>false,
    taskIdForRound:()=>'', debugLog:()=>{}};
  const ui = createToolGroupPresentation(ports);
  const renderTools = rounds => ui.renderPanel(rounds);
  const timelineMode = mode === 'report-timeline' || mode === 'report-final-timeline';
  const finalReport = mode === 'report-final' || mode === 'report-final-timeline';
  const renderTimeline = (segments, message) => renderToolSegmentTimeline(segments, message.toolRounds, {
    groupSegments: computeExecutionBatches, isSuperseded:()=>false, createSession:ui.createSession,
    renderBatch:(_segments, group, _all, renderGroups)=>renderGroups(group),
    panel:(group, all, active)=>presentToolExecutionPanel(group, all, active, ports.text, escapeHtml, ports.icon()),
  });
  featureRegistry.renderToolRoundsHTML = renderTools;
  featureRegistry.t = key=>key;
  document.addEventListener('click', handleToolExecutionDisclosureClick);
  window.mount = () => {
    if (mode === 'chat') {
      main.className = 'conversation-surface';
      main.innerHTML = '<div class="conversation-block conversation-block--tool" id="chat"></div>';
      reconcileRichCardHtml(main.firstElementChild, renderTools(rows));
    } else if (mode === 'qa') {
      main.innerHTML = '<div class="paper-mode-container"><div class="paper-body"><div class="paper-right">'
        +'<div class="paper-tab-panel" data-tab="qa"><div class="paper-qa-messages" id="paperQAMessages"></div>'
        +'</div></div></div></div>';
      featureRegistry._paperQAHistory = [{role:'assistant', content:'Synthetic answer', status:'done', toolRounds:rows}];
      renderPaperQA();
    } else if (mode.startsWith('report')) {
      main.innerHTML = '<div class="paper-mode-container"><div class="paper-body"><div class="paper-right">'
        +'<div class="paper-tab-panel" data-tab="report"><div class="paper-report-content" id="paperReportContent"></div>'
        +'</div></div></div></div>';
      const runtimeScope = {_captureReadingAnchor:()=>null, _loadReadingPosition:()=>null,
        _restoreReadingAnchor:()=>{}};
      const report = new Function('runtimeScope', 'createReportEventProjection', 'releaseReportArticle',
        'escapeHtml', 'renderToolRoundsHTML', 'renderSegmentTimelineHTML', 'reportSegmentsForRender',
        'renderMarkdown', 'enhanceReportArticle', 'syncReportFinishTag', 'buildReportTableOfContents',
        'mountReportArticle', 't', reportSource + '\nreturn {paint:_paintReportFromState};')(
          runtimeScope, ()=>()=>{}, ()=>{}, escapeHtml, renderTools, timelineMode?renderTimeline:()=>'', reportSegmentsForRender,
          text=>'<p>'+escapeHtml(text)+'</p>', ()=>[], ()=>{}, ()=>'', ()=>{}, key=>key);
      const stream = window.reportStream = {status:finalReport?'done':'running',lang:'en',toolRounds:rows,
        segments:timelineMode?rows.map(row=>({type:'tool_use',id:row.toolCallId,llmRound:row.llmRound})):[],
        thinkingText:'',fullText:finalReport?'Synthetic report':'',contentStarted:finalReport};
      const view = window.reportView = {kind:'report',containerId:'paperReportContent',idPrefix:'report',stream};
      window.paintReport = ()=>report.paint(view);
      paintReport();
    } else {
      main.innerHTML = '<div class="paper-mode-container"><div class="paper-body"><div class="paper-left">'
        +'<div class="paper-pdf-container" id="paperPdfViewer"></div></div></div></div>';
      const stream = window.recStream = newRecStream('Synthetic recommendation');
      stream.status = 'done'; stream.interpreted = true; stream.toolRounds = rows;
      featureRegistry._recStream = stream;
      paintRecommendNow();
      main.querySelector('[data-rec-research]').open = true;
    }
    const after = document.createElement('button'); after.type='button'; after.id='after-panel';
    after.textContent='After panel'; main.append(after);
  };
  window.paintAgain = () => {
    if (mode === 'chat') reconcileRichCardHtml(document.querySelector('#chat'), renderTools(rows));
    else if (mode === 'qa') renderPaperQA();
    else if (mode.startsWith('report')) paintReport();
    else paintRecommendNow();
  };
  window.startEvent = () => {
    const next = {type:'tool_start',roundNum:5,toolName:'read_files',query:'Synthetic event',toolCallId:'call5'};
    if (mode === 'qa') applyQAEvent(featureRegistry._paperQAHistory[0],next);
    else if (mode === 'recommend') applyRecommendEvent(recStream,next);
    else rows.push({...next,llmRound:5,status:'searching',attentionKind:'routine'});
    if (timelineMode) reportStream.segments.push({type:'tool_use',id:'call5',llmRound:5});
    paintAgain();
  };
  window.finishEvent = () => {
    if (mode === 'qa') applyQAEvent(featureRegistry._paperQAHistory[0],{type:'tool_done',roundNum:5});
    else if (mode === 'recommend') applyRecommendEvent(recStream,{type:'tool_done',roundNum:5});
    else rows[rows.length - 1].status = 'done';
    if (finalReport) reportStream.fullText += ' updated';
    paintAgain();
  };
  mount();
}"""


def _snapshot(page):
    return page.locator('.ptool-panel').evaluate("""panel => {
      const head=panel.querySelector(':scope > .ptool-panel-header');
      const body=panel.querySelector(':scope > .ptool-panel-body');
      const action=body.querySelector('.fixture-action');
      action.focus();
      const focusable=document.activeElement===action;
      const shown=body.getClientRects().length>0 && getComputedStyle(body).display!=='none'
        && getComputedStyle(body).visibility!=='hidden';
      return {expanded:head.getAttribute('aria-expanded'), collapsed:panel.classList.contains('collapsed'),
        display:getComputedStyle(body).display, shown, focusable,
        count:body.querySelectorAll('[data-prn]').length,
        directRelationship:head.nextElementSibling===body, button:head.tagName,
        ariaControls:head.getAttribute('aria-controls')};
    }""")


@pytest.mark.parametrize('mode', ['chat', 'qa', 'report', 'report-final', 'report-timeline',
                                  'report-final-timeline', 'recommend'])
@pytest.mark.parametrize('theme', ['light', 'dark'])
@pytest.mark.parametrize('width', [390, 1180], ids=['compact', 'wide'])
def test_paper_and_chat_panel_visibility_focus_and_repaint(browser, owners, application_css, report_source,
                                                        mode, theme, width):
    # A fresh incognito context, offline with all requests aborted: no app/server state.
    context = browser.new_context(viewport={'width': width, 'height': 1000}, offline=True,
                                  service_workers='block', reduced_motion='reduce', office=True)
    requests = []
    context.route('**/*', lambda route: (requests.append(route.request.url), route.abort()))
    page = context.new_page()
    errors = []
    page.on('pageerror', lambda error: errors.append(str(error)))
    try:
        page.set_content('<!doctype html><html><head></head><body></body></html>')
        page.evaluate('(theme)=>document.documentElement.dataset.theme=theme', theme)
        page.add_style_tag(content=application_css)
        # Permit the real shells to lay out on the detached fixture viewport.
        page.add_style_tag(content='body{display:block;height:auto;overflow:auto}'
                                  '#fixture .paper-mode-container{display:block;position:static;height:auto}'
                                  '#fixture .paper-body{height:auto;min-height:0}'
                                  '#fixture .paper-right,#fixture .paper-left{display:block;min-width:0}'
                                  '#fixture .paper-tab-panel{display:block;height:auto}'
                                  '#fixture .paper-pdf-container{display:block;height:auto}')
        page.add_script_tag(content=owners)
        page.evaluate(_SETUP, {'mode': mode, 'reportSource': report_source, 'count': 4})
        initial = _snapshot(page)
        print(f'initial mode={mode} theme={theme} width={width} {initial}')
        assert initial['count'] == 4 and initial['directRelationship'] and initial['button'] == 'BUTTON'
        assert (initial['expanded'], initial['collapsed'], initial['shown'], initial['focusable']) == \
               ('false', True, False, False), initial
        assert page.get_by_role('button', name='Open synthetic evidence').count() == 0

        head = page.locator('.ptool-panel > .ptool-panel-header')
        head.focus()
        head.press('Enter')
        expanded = _snapshot(page)
        assert (expanded['expanded'], expanded['collapsed'], expanded['shown'], expanded['focusable']) == \
               ('true', False, True, True), expanded
        assert page.get_by_role('button', name='Open synthetic evidence').count() == 4
        # The native nested disclosure remains independent of the outer ARIA button.
        nested = page.locator('.ptool-panel-body details').first
        nested.locator('summary').focus()
        nested.locator('summary').press('Space')
        assert not nested.evaluate('(element)=>element.open')
        assert head.get_attribute('aria-expanded') == 'true'
        nested.locator('summary').press('Enter')
        assert nested.evaluate('(element)=>element.open')
        assert head.get_attribute('aria-expanded') == 'true'
        head.focus()
        head.press('Space')
        collapsed = _snapshot(page)
        assert (collapsed['expanded'], collapsed['shown'], collapsed['focusable']) == ('false', False, False), collapsed
        # A tab from the control must never enter a hidden descendant.
        head.focus()
        page.keyboard.press('Tab')
        assert not page.evaluate("document.activeElement.closest('.ptool-panel-body') !== null")
        # A live event exposes a non-foldable active panel; settlement and a
        # reconnect/remount must not desynchronize ARIA and paint.
        page.evaluate('startEvent()')
        active = page.locator('.ptool-panel')
        assert active.get_attribute('data-attention') == 'active'
        assert active.locator(':scope > .ptool-panel-header').get_attribute('aria-expanded') is None
        assert active.locator(':scope > .ptool-panel-body').is_visible()
        page.evaluate('finishEvent()')
        event = _snapshot(page)
        assert event['count'] == 5, event
        assert (event['expanded'] == 'true') == event['shown'], event
        assert event['focusable'] == event['shown'], event
        page.evaluate('mount()')
        remount = _snapshot(page)
        assert remount['count'] == 5, remount
        assert (remount['expanded'] == 'true') == remount['shown'], remount
        assert remount['focusable'] == remount['shown'], remount
        # Print sees the same folded/expanded state and does not expose hidden focusables.
        page.emulate_media(media='print')
        printed = _snapshot(page)
        assert (printed['expanded'] == 'true') == printed['shown'], printed
        assert printed['focusable'] == printed['shown'], printed
        assert not errors, errors
        assert not requests, requests
    finally:
        context.close()


@pytest.mark.parametrize('mode', ['qa', 'report', 'report-final', 'report-timeline',
                                  'report-final-timeline', 'recommend'])
def test_full_paper_projection_is_reachable_after_disclosure(browser, owners, application_css, report_source, mode):
    """The 101-round projection stays complete and both endpoints are usable."""
    context = browser.new_context(viewport={'width': 1180, 'height': 1000}, offline=True,
                                  service_workers='block', reduced_motion='reduce', office=True)
    requests = []
    context.route('**/*', lambda route: (requests.append(route.request.url), route.abort()))
    page = context.new_page()
    errors = []
    page.on('pageerror', lambda error: errors.append(str(error)))
    try:
        page.set_content('<!doctype html><html><head></head><body></body></html>')
        page.evaluate("document.documentElement.dataset.theme='light'")
        page.add_style_tag(content=application_css)
        page.add_style_tag(content='body{display:block;height:auto;overflow:auto}'
                                  '#fixture .paper-mode-container{display:block;position:static;height:auto}'
                                  '#fixture .paper-body{height:auto;min-height:0}'
                                  '#fixture .paper-right,#fixture .paper-left{display:block;min-width:0}'
                                  '#fixture .paper-tab-panel{display:block;height:auto}'
                                  '#fixture .paper-pdf-container{display:block;height:auto}')
        page.add_script_tag(content=owners)
        page.evaluate(_SETUP, {'mode': mode, 'reportSource': report_source, 'count': 101})
        panel = page.locator('.ptool-panel')
        head = panel.locator(':scope > .ptool-panel-header')
        assert panel.locator('[data-prn]').count() == 101
        assert panel.locator('[data-prn="1"]').count() == 1
        assert panel.locator('[data-prn="101"]').count() == 1
        assert head.get_attribute('aria-expanded') == 'false'
        assert not panel.locator('.ptool-panel-body').is_visible()
        assert panel.get_by_role('button', name='Open synthetic evidence').count() == 0
        ax = context.new_cdp_session(page)
        def ax_buttons():
            nodes = ax.send('Accessibility.getFullAXTree')['nodes']
            return {node.get('name', {}).get('value') for node in nodes
                    if not node.get('ignored') and node.get('role', {}).get('value') == 'button'}
        assert 'Open synthetic evidence 1' not in ax_buttons()
        assert 'Open synthetic evidence 101' not in ax_buttons()
        for number in (1, 101):
            panel.locator(f'[data-prn="{number}"] .fixture-action').evaluate('(node)=>node.focus()')
            assert not page.evaluate("document.activeElement.classList.contains('fixture-action')")
        head.focus()
        head.press('Enter')
        assert head.get_attribute('aria-expanded') == 'true'
        for number in (1, 101):
            label = f'Open synthetic evidence {number}'
            action = panel.locator(f'[data-prn="{number}"]').get_by_role('button', name=label, exact=True)
            action.scroll_into_view_if_needed()
            assert action.is_visible()
            action.focus()
            assert action.evaluate('(node)=>document.activeElement===node')
            assert label in ax_buttons()
        head.focus()
        head.press('Space')
        assert head.get_attribute('aria-expanded') == 'false'
        assert not panel.locator('.ptool-panel-body').is_visible()
        assert panel.get_by_role('button', name='Open synthetic evidence').count() == 0
        assert 'Open synthetic evidence 1' not in ax_buttons()
        assert 'Open synthetic evidence 101' not in ax_buttons()
        assert not errors, errors
        assert not requests, requests
    finally:
        context.close()
