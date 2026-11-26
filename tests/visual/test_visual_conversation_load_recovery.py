"""Cold conversation open when its snapshot read fails.

Real local app and Chromium with synthetic owner-scoped Turns. A failing
snapshot must be visible (the server's own reason), must retry on its own, and
must recover through the browser's existing wake path. Timings are diagnostics
written to ``TOFU_LOAD_RECOVERY_OUTPUT``; assertions are state/work based, not
host wall-clock thresholds.
"""
from __future__ import annotations

import json
import os
import re
import time
import uuid
from pathlib import Path

import pytest

pytestmark = pytest.mark.visual


def test_failed_cold_open_is_visible_retried_and_recoverable(browser, live_server):
    from playwright.sync_api import expect
    from tests.conftest import _dismiss_onboarding_modals

    prefix = 'load-recovery-' + uuid.uuid4().hex[:10]
    startup = prefix + '-start'
    target = prefix + '-target'
    request_context = browser.new_context()

    def append(cid, command, actor, projection, create=False):
        body = {'commandId': f'{prefix}-{cid}-{command}', 'actor': actor, 'kind': 'text',
                'projection': projection}
        if create:
            body['conversation'] = {'allowCreate': True, 'title': cid, 'createdAt': 100, 'settings': {}}
        response = request_context.request.post(f'{live_server}/api/v4/conversations/{cid}/turns/settled', data=body)
        assert response.status == 200, response.text()

    append(startup, 'start', 'human', {'content': 'Load recovery start'}, create=True)
    append(startup, 'answer', 'assistant', {'content': 'Load recovery start answer'})
    append(target, 'input', 'human', {'content': 'Load recovery target question'}, create=True)
    append(target, 'answer', 'assistant', {'content': 'Load recovery target answer'})

    context = browser.new_context(service_workers='block', viewport={'width': 1280, 'height': 800})
    context.add_init_script(f"sessionStorage.setItem('tofu_activeConvId', '{startup}');")
    failing = {'on': True}

    def fail_snapshot(route):
        if not failing['on']:
            route.continue_()
            return
        route.fulfill(
            status=503, content_type='application/json',
            body='{"ok":false,"error":{"code":"database_unavailable",'
                 '"message":"Synthetic storage outage"}}')

    context.route(re.compile(rf'.*/api/v4/conversations/{re.escape(target)}/sync\?.*'), fail_snapshot)
    page = context.new_page()
    errors, sync_requests = [], []
    page.on('pageerror', lambda error: errors.append(str(error)))
    page.on('request', lambda request: sync_requests.append(request.url)
            if f'/conversations/{target}/sync?' in request.url else None)
    output_dir = os.environ.get('TOFU_LOAD_RECOVERY_OUTPUT', '').strip()
    output = Path(output_dir) if output_dir else None
    if output is not None:
        output.mkdir(parents=True, exist_ok=True)
    try:
        page.goto(live_server, wait_until='domcontentloaded')
        _dismiss_onboarding_modals(page)
        expect(page.locator('#chatInner')).to_contain_text('Load recovery start answer', timeout=20000)
        page.evaluate("""(id) => {
          window.__loadRecovery = {click: null, notice: null, reason: null, noticeText: '', recovered: null};
          const item = document.querySelector('.conv-item[data-conv-id="' + id + '"]');
          item.addEventListener('pointerdown', () => {
            window.__loadRecovery.click = performance.now();
          }, true);
          const host = document.getElementById('chatInner');
          const check = () => {
            const notice = host.querySelector('[data-sync-state="recovering"]');
            if (notice && window.__loadRecovery.notice === null) {
              window.__loadRecovery.notice = performance.now();
            }
            if (notice) {
              const text = notice.textContent || '';
              window.__loadRecovery.noticeText = text;
              if (text.includes('Synthetic storage outage') && window.__loadRecovery.reason === null) {
                window.__loadRecovery.reason = performance.now();
              }
            }
            if ((host.textContent || '').includes('Load recovery target answer')
                && window.__loadRecovery.recovered === null) {
              window.__loadRecovery.recovered = performance.now();
            }
          };
          new MutationObserver(check).observe(host, {subtree: true, childList: true, characterData: true});
        }""", target)
        page.locator(f'.conv-item[data-conv-id="{target}"]').click(position={'x': 12, 'y': 12})

        notice = page.locator('#chatInner [data-sync-state="recovering"]')
        expect(notice).to_be_visible(timeout=10000)
        # The banner must carry the server's own reason, not a generic spinner.
        expect(notice).to_contain_text('Synthetic storage outage', timeout=10000)
        expect(notice).to_contain_text(re.compile(r'重试|retrying', re.I), timeout=10000)

        # A failed cold open must be retried by its owner without owner action.
        page.wait_for_function('() => window.__loadRecovery.reason !== null', timeout=10000)
        before = page.evaluate('() => window.__loadRecovery')
        page.wait_for_timeout(2500)
        assert len(sync_requests) >= 2, sync_requests

        failing['on'] = False
        online_at = page.evaluate('performance.now()')
        recovered_at = time.monotonic()
        page.evaluate("window.dispatchEvent(new Event('online'))")
        expect(page.locator('#chatInner')).to_contain_text('Load recovery target answer', timeout=20000)
        page.wait_for_timeout(200)
        expect(notice).to_be_hidden(timeout=5000)
        after = page.evaluate('() => window.__loadRecovery')
        assert after['recovered'] is not None, after
        result = {
            'clickToFirstNoticeMs': round(before['notice'] - before['click'], 1),
            'clickToVisibleReasonMs': round(before['reason'] - before['click'], 1),
            'visibleReason': notice.inner_text(),
            'syncRequestsBeforeRecovery': len(sync_requests),
            'onlineToRenderedMs': round(after['recovered'] - online_at, 1),
            'wallSecondsAfterUnblock': round(time.monotonic() - recovered_at, 3),
            'pageErrors': errors,
        }
        print('\nLOAD RECOVERY', json.dumps(result, ensure_ascii=False))
        if output is not None:
            (output / 'result.json').write_text(json.dumps(result, ensure_ascii=False, indent=2) + '\n')
        assert not errors, errors
    finally:
        context.close()
        for cid in (startup, target):
            request_context.request.delete(f'{live_server}/api/v4/conversations/{cid}')
        request_context.close()
