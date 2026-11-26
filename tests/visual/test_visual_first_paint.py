"""Cold application start: navigation to shell readiness and first transcript paint.

Real local app and Chromium with synthetic owner-scoped Turns. Timings are
diagnostics written to ``TOFU_FIRST_PAINT_OUTPUT``; assertions are state based,
not host wall-clock thresholds.
"""
from __future__ import annotations

import json
import os
import time
import uuid
from pathlib import Path

import pytest

pytestmark = pytest.mark.visual


def test_cold_start_reaches_ready_shell_and_first_transcript(browser, live_server):
    from playwright.sync_api import expect
    from tests.conftest import _dismiss_onboarding_modals

    prefix = 'first-paint-' + uuid.uuid4().hex[:10]
    conversation = prefix + '-start'
    request_context = browser.new_context()

    def append(command, actor, projection, create=False):
        body = {'commandId': f'{prefix}-{command}', 'actor': actor, 'kind': 'text',
                'projection': projection}
        if create:
            body['conversation'] = {'allowCreate': True, 'title': conversation,
                                    'createdAt': 100, 'settings': {}}
        response = request_context.request.post(
            f'{live_server}/api/v4/conversations/{conversation}/turns/settled', data=body)
        assert response.status == 200, response.text()

    append('input', 'human', {'content': 'First paint question'}, create=True)
    append('answer', 'assistant', {'content': 'First paint answer'})

    context = browser.new_context(service_workers='block', viewport={'width': 1440, 'height': 900})
    context.add_init_script(f"sessionStorage.setItem('tofu_activeConvId', '{conversation}');")
    context.add_init_script("""
      window.__firstPaint = {appReady: null, chatText: null};
      window.addEventListener('tofu:app-ready', () => { window.__firstPaint.appReady = performance.now(); });
      new PerformanceObserver(list => {
        for (const entry of list.getEntries()) {
          if (entry.name === 'first-contentful-paint') window.__firstPaint.fcp = entry.startTime;
        }
      }).observe({type: 'paint', buffered: true});
    """)
    page = context.new_page()
    errors = []
    page.on('pageerror', lambda error: errors.append(str(error)))
    output_dir = os.environ.get('TOFU_FIRST_PAINT_OUTPUT', '').strip()
    output = Path(output_dir) if output_dir else None
    if output is not None:
        output.mkdir(parents=True, exist_ok=True)
    try:
        started = time.monotonic()
        page.goto(live_server, wait_until='domcontentloaded')
        page.wait_for_function('window.__firstPaint.appReady !== null')
        app_ready_wall = time.monotonic() - started
        _dismiss_onboarding_modals(page)
        expect(page.locator('#chatInner')).to_contain_text('First paint answer', timeout=20000)
        first_chat_wall = time.monotonic() - started
        page.wait_for_timeout(500)
        metrics = page.evaluate("""() => {
          const nav = performance.getEntriesByType('navigation')[0] || {};
          const resources = performance.getEntriesByType('resource');
          return {
            appReady: window.__firstPaint.appReady,
            fcp: window.__firstPaint.fcp ?? null,
            domContentLoaded: nav.domContentLoadedEventEnd ?? null,
            load: nav.loadEventEnd ?? null,
            resources: resources.length,
            transferBytes: resources.reduce((sum, entry) => sum + (entry.transferSize || 0), 0),
          };
        }""")
        metrics.update(appReadyWallSeconds=round(app_ready_wall, 3),
                       firstTranscriptWallSeconds=round(first_chat_wall, 3),
                       pageErrors=errors)
        print('\nFIRST PAINT', json.dumps(metrics, ensure_ascii=False))
        if output is not None:
            (output / 'result.json').write_text(
                json.dumps(metrics, ensure_ascii=False, indent=2) + '\n')
        assert not errors, errors
    finally:
        context.close()
        request_context.request.delete(f'{live_server}/api/v4/conversations/{conversation}')
        request_context.close()
