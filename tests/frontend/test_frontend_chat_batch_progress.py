"""Ordinary-chat web_search batch progress reaches the shared tool slot.

The Paper report surfaces project batch receipts through their own adapters
(``frontend/src/features/paper/tool-batch-progress.ts``). Chat does not: its
``renderToolBlockHtml`` port calls ``_renderToolSlot`` directly, which routes
the live row through ``ui/tool_rounds.js::_renderBatchProgress``. This harness
renders that exact slot with chat-shaped ``web_search`` rows, so it proves the
non-Paper N/M counter and the terminal close independently of Paper.
"""
from __future__ import annotations

import json
import os

import pytest

from tests._jsdom import JS_DIR, run_harness

pytestmark = pytest.mark.unit

_BODY = r'''
const { setup } = require(process.env.JSDOM_HARNESS);
const { document, check, report } = setup({
  root: process.argv[3],
  html: '<!DOCTYPE html><body><div id="chatInner"></div></body>',
  targets: [process.argv[4], process.argv[2], process.argv[5]],
  globals: {
    _convRenderFingerprint: () => 0,
    conversations: [],
    activeStreams: new Map(),
    _featureFlags: { debug_mode: false },
    t: (key) => key,
  },
});
const rows = __ROWS__;
function render(round) {
  const host = document.createElement('div');
  host.innerHTML = _renderToolSlot(round, [round]);
  return host;
}
const live = render(rows.live);
const failed = render(rows.failed);
const settled = render(rows.settled);

check('live_slot_is_the_chat_tool_row', Boolean(live.querySelector('[data-prn="1"]')));
const livePill = live.querySelector('.ptool-batch-progress');
check('live_counter_n_over_m', livePill?.textContent.includes('1/3'));
check('live_counter_is_accessible', livePill?.getAttribute('role') === 'status'
  && livePill?.getAttribute('aria-live') === 'polite'
  && livePill?.getAttribute('aria-atomic') === 'true');
check('live_no_failure_before_one_item_fails',
  !live.querySelector('.ptool-batch-failed'));

check('failed_counter_n_over_m',
  failed.querySelector('.ptool-batch-progress')?.textContent.includes('2/3'));
check('single_failed_item_count',
  failed.querySelector('.ptool-batch-failed')?.textContent.includes('1 failed'));

check('settled_slot_still_renders', Boolean(settled.querySelector('[data-prn="1"]')));
check('settled_counter_closed', !settled.querySelector('.ptool-batch-progress'));
check('settled_failure_closed', !settled.querySelector('.ptool-batch-failed'));

report();
'''


def test_chat_web_search_batch_progress_shows_counter_and_settles():
    rows = {
        'live': {
            'roundNum': 1, 'toolCallId': 'call-chat', 'toolName': 'web_search',
            'query': 'three searches', 'status': 'searching',
            '_batchTotal': 3, '_batchDone': 1,
        },
        'failed': {
            'roundNum': 1, 'toolCallId': 'call-chat', 'toolName': 'web_search',
            'query': 'three searches', 'status': 'searching',
            '_batchTotal': 3, '_batchDone': 2, '_batchFailed': 1,
        },
        'settled': {
            'roundNum': 1, 'toolCallId': 'call-chat', 'toolName': 'web_search',
            'query': 'three searches', 'status': 'done',
            '_batchTotal': 3, '_batchDone': 3, '_batchFailed': 1,
            'results': [{'title': 'synthetic final', 'url': 'https://example.test/final'}],
        },
    }
    body = _BODY.replace('__ROWS__', json.dumps(rows))
    run_harness(
        target_js=os.path.join(JS_DIR, 'ui', 'tool_rounds.js'),
        body_js=body,
        extra_targets=[os.path.join(JS_DIR, 'ui', 'streaming_swarm_panel.js'),
                       os.path.join(JS_DIR, 'ui', 'tool_rounds_rich.js')],
        expect_pass=9,
        label='chat web_search batch progress',
    )
